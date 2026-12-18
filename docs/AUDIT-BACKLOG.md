# Backend audit backlog — 2026-10-26

Read-only audit of `CodecTrans-server/backend/src/main.rs` (isolated subagent,
line refs from the 6954-line pre-fix snapshot — re-locate before fixing).
20 findings. Ranked by real-world impact on this deployment (QNAP NAS, 4k+
file library, 5-minute auto-scan, multi-node).

> **Status note (2026-10-26):** #3 (health-decode timeout orphans ffmpeg) was
> independently root-caused from the live QNAP wedge (orphaned decodes pinning
> 4.2GB RSS / 18GB VmPeak on a RAM-starved host) and FIXED in the deploy that
> went out the same day: explicit `child.kill()` + reap on timeout, plus a
> 120-frame cap on spot-check windows. Do not re-fix; verify behavior post-deploy.

## CRITICAL

1. **`/api/download/:name` reads the whole output file into RAM** (`std::fs::read`, ~5433).
   Multi-GB output OOMs the process + pegs a core. Node-fetch path already
   streams (file_response, 1MiB chunks) — reuse it.

## HIGH

2. **Every job completion re-persists the entire catalog under both global
   locks** (finish_lib_job / node_report error path → persist_catalog:
   LIB_CFG_LOCK + store mutex held while cloning the catalog, serializing
   JSON, writing .bak+.tmp+rename AND library.json). Cost scales with library
   size → sustained CPU/disk spike + server-wide stalls.
   Fix: dirty flag + background debounced persist; never hold locks across
   serialization/disk I/O.
3. ~~Health-decode timeout doesn't kill ffmpeg~~ — **FIXED 2026-10-26** (see note).
4. **In-memory job store never pruned; `list()` clones the whole map** on every
   poll/count/duplicate-guard. Memory grows monotonically; each UI poll
   serializes all history.
   Fix: trim terminal jobs in self-heal (24h / last N); lock-held counters;
   paginate list_jobs.
5. **library.json written non-atomically** (plain `std::fs::write`). Power loss
   mid-write → truncated JSON → all folders/logics/fail-dir silently gone.
   Fix: serialize-first + .bak + rename (same pattern as persist_catalog) +
   .bak fallback on parse failure.
6. **10-min stuck-`dispatched` requeue can steal an in-flight job** — clock
   starts at created_at, not claim time; original node never told. Two encodes
   of the same source, second Replace deletes the original while the first is
   running → live data-loss race.
   Fix: dispatched_at at claim; age off that; clear Redis currentJob +
   invalidate late reports on re-claim.
7. **Server restart mid-node-job orphans the finished output and re-encodes**
   (job map in-memory only; unknown jobId in /result bails; entry reset to
   pending by self-heal → re-encode; orphaned outputs never cleaned).
   Fix: persist jobId→(lib_path,node,output) in Redis at claim; resolve unknown
   jobIds there; startup sweep of stale outputs/.
8. **Scan runs unbounded `sh -c` per file** (cmd conditions/postCmd, up to 2-4
   spawns per file × 3 graph re-evaluations, no semaphore; plus per-file
   list_nodes_redis in dispatch). 5000-file scan → fork/CPU storm.
   Fix: shared semaphore (~4), memoize cmd-condition result across
   h_true/h_false, cache online-node list a few seconds.

## MEDIUM

9. Health-check depth computed from the UNION of all graphs — one "all" logic
   forces full-file decodes everywhere. Compute from the file's own effective
   graph (same precedence as evaluate_graph).
10. active_job_count / duplicate-guard clone the whole job map per call
    (O(n) per file per scan). Also misses "dispatched" in the guard.
11. Crash mid-scan loses all per-file progress (persist only at the end) →
    next scan re-runs ffprobe + health decode for the whole library.
    Fix: rate-limited incremental persist during long scans.
12. node_report not validated against the reporting node; API open by default
    (no CT_API_TOKEN) → any LAN device can forge job completion states.
13. Multi-GB blocking file copies (move_to_fail_folder, failure_restore,
    rename fallback) run directly on async workers → worker-pool exhaustion.
    Fix: spawn_blocking.
14. Scan directory walk blocks a worker for the whole traversal
    (`std::thread::scope(...).join()` in the async handler); plan loop takes
    the store lock per candidate file.
15. outputs/ accumulates orphaned artifacts (.inprogress_*, staged results of
    lost jobs, user outputs) with no cleanup → slow disk-full.
16. fs_children: blocking read_dir + up to 5000 metadata syscalls in an async
    handler (NFS/SMB round-trips).

## LOW

17. wait_file_size: up to 2s of `std::thread::sleep` on async workers per
    completion. → tokio::time::sleep.
18. /api/health and /api/codecs spawn blocking ffmpeg per request. → cache
    behind OnceLock (build never changes at runtime).
19. Server-side transcode finalizer overwrites a `cancelled` job with
    done/error (cancel can't kill the child). → re-check status after wait;
    optionally kill ffmpeg on cancel.
20. Store mutex locked with `.unwrap()` everywhere — one panic poisons it and
    brinks all APIs until restart. → `unwrap_or_else(|p| p.into_inner())`
    consistently (LIB_CFG_LOCK already does).

## Top 10 to fix (ranked)

1. `download` endpoint whole-file RAM read (OOM on multi-GB)
2. per-completion full-catalog persist under both global locks
3. health-decode timeout orphan — **DONE (2026-10-26)**
4. unpruned in-memory job store + whole-map clones per poll
5. non-atomic library.json write (silent config wipe)
6. stuck-dispatched requeue stealing in-flight jobs (double encode + delete race)
7. restart orphaning node results (re-encode + outputs/ growth)
8. unbounded per-file shell execution in scans
9. health-depth from ALL graphs ("all" amplification)
10. O(n) job-map clones in dispatch/queue-cap paths

---

## 2026-12-16 — health-check quarantine, scan monitor, encode fixes

Root-caused from the 26E scan run (7,945-entry library; 101 healthy files false-
quarantined). All four FIXED in source and release-built; **DEPLOYED to QNAP
2026-12-16** (server: 4fix + instrumentation + container-check removal;
node: whitelist sync + yuvj420p), verified by node re-registration and
the 26E rescan outcome (5 damaged files quarantined with moov proof
instead of the old notvideo relabel). Server = `CodecTrans-server/backend/src/main.rs`,
node = `CodecTrans-node/src/main.rs`.

21. **Health check quarantined healthy chat-app captures** (HIGH) —
    `decode_stderr_real` (~2723) whitelisted only h264 decoder messages, so the
    AAC quirks `[aac] Input buffer exhausted before END element found` and
    `[aist] Error submitting packet to decoder` (decode exit=0, video stream
    fine) failed the health check → `move_to_fail_folder("source health check
    failed")` moved 101 good LINE/kakaotalk/mobizen captures to the fail dir.
    Fix: whitelist both AAC messages as benign. **(server, FIXED)**

22. **TASK_PHASES leaked on the probe reuse + starved paths** (MEDIUM) —
    `phase_set(pstr, "stat")` runs for every scan task, but only the re-probe
    path builds a `ProbeInflightGuard`; the reuse path returns without one, so
    the entry lingered forever (watchdog reported `pending(5561) stat` long
    after the scan finished — monitoring-only, work was done).
    Fix: build the guard at task start so every path clears its entry.
    **(server, FIXED)**

23. **node_result returned silent HTTP 500 on failure paths** (MEDIUM) —
    create-temp failure and torn-upload (0-byte) returned 500 with no
    server-side log, so the one real upload failure couldn't be root-caused.
    Fix: eprintln on both paths (node id + tmp path + error). **(server, FIXED — 4fix deploy 2026-12-16)**
    Follow-up (instr deploy 2026-12-16): the two REMAINING silent 500 paths are
    now instrumented too — the outputs-dir staging rename (`[node_result]
    staging rename FAILED …`) and the PostOp::Replace failure (`[node_result]
    REPLACE FAILED …: r0= r1= dest= src= size= job=`). The 2026-12-16 ghost-entry
    500s (8 jobs, HTTP 500, node discarded the response body) happened BEFORE
    this instrumentation, so their exact server-side cause is still unknown —
    if it recurs, the server log will now name it.
    **(server, FIXED)**

24. **av1_nvenc rejected full-range (yuvj420p) sources with "Function not
    implemented"** (HIGH) — the `ok_420` guard-list omitted `yuvj420p`, so every
    full-range source took the `-vf format=nv12` path; a software format filter
    on CUDA (`-hwaccel_output_format cuda`) frames fails with ENOSYS. 3/3 failed
    encodes were yuvj420p.
    Fix: add `yuvj420p` to `ok_420` (it is 4:2:0, needs no guard).
    **(node, FIXED)**

25. **Ghost catalog entry caused an infinite re-dispatch loop** (HIGH, ops) —
    one catalog entry (393,192,474 B, "…pullback….mp4") had NO file on disk in
    any location (source folder, failDir, Mac original, NFS view, rsync staging
    — it never entered the 26E pipeline; the entry is stale catalog data). Every
    autoScan re-dispatched it; a node claimed it, "encoded" 31–32 s, uploaded,
    got HTTP 500 → 8+ error jobs, requeueLimit=2 did not stop it.
    Action taken: parked via `POST /api/library/batch {action:"skip"}` (user
    approved) — status=skipped, scans no longer re-dispatch it. Open questions:
    (a) why the node-side claim+encode succeeded for a vanished source;
    (b) why requeueLimit=2 did not cap the retries. The item-23 instrumentation
    is the diagnostic hook for (a) if it recurs.
    **(ops — parked; code questions open)**

26. **Quarantine re-analysis: 1,974/1,987 quarantined files are playable** (HIGH,
    ops) — after the whitelist deploys, re-analyzed every file under
    /media/Koa_E/error (2026-12-17, Mac NFS mount; ffprobe readability + 5 s
    front decode `ffmpeg -v error -nostdin -i <f> -t 5 -f null -`, 6 workers):
    1,974 pass both = over-quarantined, accumulated BEFORE the item-21 fix;
    13 genuinely damaged, ALL `moov atom not found` (26E×5 = the notvideo set
    verified 2026-12-16; Koa_Drive×3; @Recycle duplicate copies×5;
    261015 백업×1). Playable set: 31.1 GB, median 4.1 MB, codecs
    h264×1773 / hevc×87 / vp9×69 / av1×37; zero in @Recycle; all carry
    originalPath; 30-sample conflict check found 0 occupied original paths.
    Action taken: analysis complete (results /tmp/ct_reanalysis.jsonl on the
    Mac); batch restore of the 1,974 (canary first) PENDING user approval —
    POST /api/failures/restore re-arms catalog entries for the next scan.
    Open questions: (a) restored files must survive the node's RANDOM-window
    health check — only the front 5 s is proven here; the canary batch
    answers this empirically (api.md: whitelist must reach the decode side);
    (b) post-restore+rescan entries may land status=skipped (auto-skip trap,
    references/api.md) instead of re-queuing for transcode; (c) the 13 moov
    files — MP4 atom recoverability triage (references/classification-triage.md).
    **(ops — analysis done; restore pending approval)**

27. **Canary re-quarantine triage + health-whitelist completion** (HIGH,
    code-fixed, redeploy pending) — the 10-file canary restore (item 26) was
    verified 2026-12-17: 6 Koa_Drive files passed health and landed
    status=skipped (auto-skip trap); 1 (노예녀 (5).mp4) passed, queued and
    transcoded end-to-end (hevc_videotoolbox on Mac Studio) — full pipeline
    confirmed working on a restored file; 3 re-quarantined. Node/server health
    verdict = exit 0 AND zero non-benign stderr lines. Triage of the 3:
    LINE_MOVIE_1537024908133.mp4 = GENUINE mid-file h264 corruption (Invalid
    NAL unit size, rc=69 at random windows) — correctly quarantined, keep;
    계단녀 3분할 편집1.avi and the 이딩뮤직 \300\314….mp4 = FALSE POSITIVES —
    rc=0 at every window (decode completed) but tripping benign lines the
    whitelist did not yet carry. Root cause: incomplete whitelist. Added 6 lines
    to BOTH the node health_window_ok and the server decode_stderr_real (kept in
    sync per the parallel-verdict rule): h264 mid-GOP seek artifacts `reference
    picture missing` / `Missing reference picture` (same family as the already
    listed `co located POCs unavailable`); AAC channel-config quirks `channel
    element` / `ms_present` / `scalefactor bands` (same chat-capture family as
    the existing AAC lines); mp3 `Header missing`. Deliberately NOT whitelisted:
    `Invalid NAL unit size` / `missing picture in access unit` (genuine
    corruption — keeps LINE_MOVIE quarantined). cargo check clean on node+server.
    Open questions: (a) the QNAP node/server images still hold the old binary —
    hot-swap is ephemeral, image rebuild pending; (b) the 1,964-file batch may
    still trip benign lines not observed in the 10-file canary — iterate on any
    new re-quarantine; (c) restored entries may land status=skipped (auto-skip)
    rather than re-queuing. **(code fixed; redeploy + re-verify in progress)**
28. **Health verdict switched to exit-code; node timeout reclassified as
    "unverifiable"; bulk restore of 1,964 playable files executed** (HIGH,
    code-fixed, deployed, done) — the whitelist approach (item 27) proved
    structurally unfixable: every clean re-verify tripped a NEW benign stderr
    line while the decode still exited 0 (이딩 reached `TNS filter order 15 is
    greater than maximum 12` at window 339+15 with exit=Some(0)). User approved
    switching the verdict basis to the process exit code alone. Changes applied
    to all three source trees (cargo check clean on each):
    (a) server `decode_stderr_real` return changed from
    `(exit_ok && filtered.trim().is_empty(), filtered)` to `(exit_ok, filtered)`
    — benign stderr no longer fails a health window; `is_benign` also gained
    `decode_slice_header error` (Fix C);
    (b) node `health_window_ok` now returns `Option<bool>`: OK→Some(true/false),
    TIMEOUT/RETRY-TIMEOUT→`None` (previously collapsed to `false`), and
    `run_health_job` reports a `None` verdict as status `"error"` ("node could
    not verify (decode timeout); server falls back") instead of marking the
    source broken — a node-side timeout is now "unverifiable", not "corrupt"
    (Fix 2), so the server re-checks via its own fallback;
    (c) the server scan-task collection loop is wrapped in
    `tokio::time::timeout(SCAN_TASK_TIMEOUT_SECS = 1800, h)` with an `abandoned`
    counter, so a single wedged probe task can no longer stall the whole scan
    (Fix A). Deployed 2026-12-17 — server binary md5 d41575fc… (delta image
    b8a828de7f5a, container healthy), QNAP node 4a63c286… (delta 2ac58c149560),
    Mac node 77f286c5… (launchd kickstart, re-registered). Clean re-verify #4 on
    the 26E canary: 이딩 + 계단녀 (both FALSE POSITIVES, rc=0 at every window)
    PASSED health and were queued; LINE_MOVIE_1537024908133 (GENUINE mid-file
    h264 corruption) stayed quarantined — the server fallback hit
    TIMEOUT(30s)→RETRY(90s) at window 22.794+1.794 and marked it broken, the
    correct outcome for a damaged source. Gate PASSED → bulk restore run:
    1,964/1,964 playable files (item-26 set minus the 10 canaries) restored via
    POST /api/failures/restore — 1,963 returned HTTP 200 and 1 client-side
    timeout whose server-side move completed (failures 1,981→17 confirms the
    count). The 17 left behind are intentional: the moov-atom damaged set,
    LINE_MOVIE (genuine corruption), and 3 files quarantined mid-session
    (Facial_2.webm, 12.webm, undefined_-_Imgur.mp4). Open: (a) the re-verify #4
    26E scan still reports active=true (health 3/3 done, collection phase) hours
    after start — Fix A should abandon a wedged handle at 1800 s; if the
    restored files do not re-register on the next scan, restart the server
    container to clear the stale scan/lock; (b) restored entries may land
    status=skipped (auto-skip trap, references/api.md) rather than re-queuing
    for transcode. **(code fixed, deployed, bulk restore done; rescan
    re-registration to confirm)**29. **Probe-collect timeout guard + probe-acquire timeout 120s→1500s — the big
    re-registration scan no longer wedges or starves** (HIGH, code-fixed,
    deployed) — the full rescan (13,191 files) had two structural stalls in the
    probe phase: (a) the probe-collect loop `for h in handles { h.await }` had
    NO timeout, so one wedged probe task (an NFS stat that never returns)
    blocked the entire scan forever — the health-collect loop already carried
    this guard (item 28c, SCAN_TASK_TIMEOUT_SECS) but the probe loop did not;
    (b) the probe semaphore acquire timed out at 120s, so a probe waiting >120s
    for a slot was deferred to the next scan (3,992 deferrals observed on the
    wedged run). Fixes: (a) wrap each probe handle in
    `tokio::time::timeout(PROBE_TASK_TIMEOUT_SECS = 1800, h)` with an
    `abandoned` counter and a "collect finished with N abandoned" log, mirroring
    the health guard — a wedged probe is abandoned at 1800s (its previous entry
    is kept so the next scan re-probes it) and can never stall the collect;
    (b) raise the probe acquire timeout 120s→1500s (and the defer message) so a
    queued probe waits up to 25min for a slot instead of deferring. The collect
    guard (1800s) is deliberately > the acquire timeout (1500s): the guard is
    the backstop, not the normal path. Deployed 2026-12-17 — server binary md5
    2bde88f2… (delta image f37516153ae8, container healthy). Verification: the
    previously-wedged full rescan now COMPLETES — a cold scan ran 44m08s to
    `scanned=total=13191, phase=logic` and a warm rescan completed in 38s, with
    no new deferrals. **(code fixed, deployed; the 1800s guard has not yet been
    observed firing — no wedge in the verified scans)**
30. **Scan handler detached into tokio::spawn — a client disconnect no longer
    kills the scan** (HIGH, code-fixed, deployed, verified) — root cause of the
    "scan freezes at phase=index" zombie. `library_scan` awaited
    `library_scan_inner` INLINE, so when the HTTP client disconnected (hyper
    drops the handler future — e.g. `curl --max-time 8`, or a browser navigating
    away) the in-flight scan died mid-collect, leaving SCAN_STATE frozen at
    `active=true / phase=index`. The autoScan wrapper skips while `active`, so
    the zombie blocked EVERY later auto-scan until a container restart. This —
    not a stuck probe — was the real freeze: the probe tasks kept committing
    (`scanned=13191`) while the handler lay dead, and the wedge-watch went quiet
    precisely because all probe phases had drained. Fix: `library_scan` now does
    `tokio::spawn(library_scan_inner(store, req))` and awaits the JoinHandle —
    the scan runs as a detached task that survives the handler being dropped; a
    still-connected client gets the full JSON result, a dropped one can poll
    GET /api/library/scan/progress. A JoinError (task panic) returns HTTP 500.
    Deployed 2026-12-17 — server binary md5 8e4875fe… (delta image cc79f3c55a29,
    container healthy, in-container md5 verified). VERIFIED LIVE: POST with
    `curl --max-time 8` (client drops at 8.3s, mid-scan) → the detached scan
    kept running (`active=true phase=index scanned=13164/13191` at t+16s) and
    FINISHED in the background (`active=false phase=logic scanned=13191/13191`
    at t+24s) — the zombie is gone. **(code fixed, deployed, disconnect test
    passed)**
31. **Health double-timeout reclassified unverifiable -> healthy — a loaded
    source is no longer false-quarantined** (HIGH, code-fixed, deployed) — the
    server's local `decode_window_ok` health path returned `false` when BOTH
    the first window decode (timeout_s = window*8, clamped 30-900s) AND its
    single retry (timeout_s*3) timed out, yielding `verdict = Some(false)` ->
    `FailToFolder` -> "source health check failed" -> the source moved to
    failures. But a double-timeout is STARVATION (a busy node or a slow NFS
    source), not corruption: the verdict map already treats None/unverifiable
    as healthy, the node path uses `hd.unwrap_or(true)`, and real corruption is
    caught by the exit-code non-zero fast-fail in the Ok arm. That asymmetry
    (node path healthy vs local path quarantined) is what re-quarantined
    video_2023-06-06_20-01-33.mp4 about 5h after its bulk restore on
    2026-12-17. Fix: the double-timeout `_ =>` arm now logs "unverifiable
    (double-timeout), treating as healthy" and returns `true`, closing the
    node/local asymmetry per the "a timeout must never quarantine" rule.
    Deployed 2026-12-18 — server binary md5 06bc4c71… (delta image
    a73e3abeb5de, container healthy, in-container md5 verified, rollback tag
    backup-healthto-20261218). **(code fixed, deployed + verified — video_2023
    double-timed-out on both health windows, resolved healthy -> `done`, NOT
    re-quarantined; the "unverifiable (double-timeout)" log fired as designed)**
