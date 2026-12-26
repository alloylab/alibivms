# Alibi VMS stability review

## Implementation update

All eight findings below have corresponding code changes. The original review follows for context. Export names now include a channel ID, and file publication uses exclusive moves. Close prompts during active downloads, then allows twelve seconds for worker cleanup before logout, and aborts workers that overrun. Motion searches retry independently with a maximum catch-up window of 24 hours. RTSP limits are 64 KiB for headers and 4 MiB for bodies.

Later review work also pinned direct RTSP URLs to the configured NVR, kept every player on the local proxy, and moved clip capture off the proxy URL so ffmpeg never sees the token. Re-run the isolated workspace tests after those changes; the counts in the next paragraph are from the earlier stability pass.

The Linux workspace built successfully and passed 51 standard desktop tests and 18 LAPI tests. Concurrent publication, child cancellation and audit rotation each passed 20 additional runs during the first pass. A local RTSP fixture alternated eight interrupted and successful connections. FFmpeg verified real MP4 fixtures, including a truncated file. A separate 65-second software decoder test processed 2,605 frames.

The Linux GUI rendered Live, Playback and Downloads under a private headless Wayland compositor. The test started with a synthetic offline recorder and a disposable profile. It exercised settings migration and reopening with the owner-only fallback key. No physical camera, real relay account, GPU failure or native credential store was used. Windows and macOS regression jobs are configured in CI and have not run here.

A separate 24-hour synthetic test started during development. Its log is in `var/decoder-soak-20261226.log` on the test machine. That run covers GStreamer decode and periodic pipeline recreation, not a full GTK session. A pass requires the final success line and at least 86,400 elapsed seconds.

## Original findings

The highest priority is preserving the identity and contents of exported footage. Two independent naming problems affect exports. Fixing either alone leaves the other possible.

Source references below are relative to `crates/alibivms/src` unless specified. These are code review findings. The suggested regression tests describe acceptance criteria for future fixes.

## High priority

### 1. Different cameras can share a working file

`download.rs:258–273,359,481–488,651–654`. The working filename uses site ID, sanitized camera name and start time. Duplicate labels, labels consisting entirely of non-ASCII characters, and labels like “Front Door” and “Front/Door” can produce identical paths. Remux runs with overwrite enabled. The second camera can replace the first before ZIP assembly, leaving two references to one file. A failed second remux can also damage a previously successful output.

Include the numeric channel in every working filename and ZIP entry. Deduplicate repeated channel IDs at job creation. Keep a readable label where available. Test identical, punctuation-equivalent and non-Latin names using distinct video fixtures. Open the finished ZIP and compare each entry with its source. Repeat with the second remux failing.

### 2. Concurrent jobs can overwrite a finished export

`download.rs:319–340,642–649,682–686`. Two jobs can both see a free name before either renames its file. Jobs with different end times or stream quality can share that name. On filesystems permitting replacement, both jobs can report success and point to the later file. The cross-filesystem fallback also checks a temporary name before opening it with truncation.

Create an exclusive temporary file per job on the destination filesystem. Publish using a no-replace operation and retry suffixes on a name conflict. Preserve the fast path where supported. Only use the copy fallback for errors it can resolve. Synchronize two test jobs just before publication and verify both payloads and an existing destination survive. Repeat across volumes and cancel one copy.

### 3. One faulty camera slows unrelated motion alerts

`motion.rs:96–165`. Any channel error increments backoff for its entire site. A single permanently failing channel can take healthy siblings from a 30-second cadence to eight minutes between rounds. Each site also collects every channel result before delivering any, and the next global round waits for every site. With two requests per site and 20-second timeouts, a sufficiently large queue can exceed the ten-minute recording lookup window.

Track failures per camera, reserving site backoff for shared outages. Deliver results as they finish and schedule sites independently with bounded concurrency. Track the last successful query time to cover gaps. Use a simulated clock with one failing channel, a healthy sibling and a second healthy site. Verify both healthy cameras keep polling and each motion event appears once.

### 4. Closing the app skips active downloads

`ui/window.rs:235–255`, `app.rs:16–19`, `download.rs:133–143,195–211,321–335,401–413`. Shutdown waits for logout and audit writes only. The static runtime gives no assurance that download futures will drop before exit. FFmpeg may outlive the UI, and interrupted destination copies can leave partial files outside the startup cleanup directory.

Offer to wait or cancel when exports are active. On cancellation, stop accepting jobs, signal workers and await child exit and temporary-file cleanup before logout, with a bounded fallback. Track owned partial files for recovery. Test close during capture, remux, ZIP and cross-volume copy. Verify no child survives and existing exports are unchanged.

## Additional reliability improvements

### 5. Cancellation can lose a race with publication

`download.rs:290–321,443–461,495–530`. A single-camera cancellation during duration probing or thumbnail extraction can still end in Ready. Neither helper observes the token and a same-volume rename has no further check. The capture watchdog also treats repeated identical timestamps as progress, while speed reports can keep extending the deadline.

Bound helper runtimes, terminate dropped probes, and define a final transition after which cancellation is unavailable. Refresh the stall timer only on increasing media time and cap the adaptive deadline. Test a hanging probe, cancellation during thumbnail creation and a fake encoder repeating one timestamp.

### 6. Late playback responses influence a new selection

`ui/playback.rs:373–417,489–506`. Switching cameras or sites on the same day clears records, but an old response passes the day check and repopulates the map. Seek snapping and first-recording lookup consider every map value. An unselected camera can therefore determine where playback starts. Old failures can also generate misleading messages.

Use a generation counter per reload and discard stale successes and failures. Restrict seek calculations to selected cameras. Test A → B and A → B → A with responses completing in reverse order. The calendar already checks a selection-aware key.

### 7. PTZ buttons can retain workers after tile replacement

`ui/tile.rs:550–556,902–929,988–1016,1037–1072`. Each button owns its gesture controller. The controller callbacks capture strong button references and the PTZ link, which keeps the command sender alive. Replacing popovers can retain old controls and waiting tasks.

Use weak button references or resolve the widget from the controller. Ensure held motion is released on teardown. Repeatedly switch PTZ cameras, drain the GTK main loop and assert old weak references expire and worker counts return to baseline.

### 8. RTSP parsing needs bounded reads

`rtsp_proxy.rs:51–71`. The header limit runs after reading a whole line. Body allocation uses the declared length without a ceiling. A malformed response can exhaust memory instead of failing one stream.

Enforce the remaining header budget during reads, reject invalid or excessive body lengths before allocation and propagate a per-stream error. Test boundary sizes, incomplete messages and normal interleaved media with in-memory readers.

## Verification and release improvements

- Add pull-request checks alongside `.github/workflows/release.yml`, which runs on tags and manual dispatch. Run locked LAPI tests separately from desktop tests with GTK and GStreamer dependencies. Include the export collision tests in the first change.
- Add diagnostics for time since last successful motion search, active export phase, child process count and stream restart count. Use these to check long-running sessions during repeated site outages and camera changes.
- For release smoke testing, exercise direct and cloud playback, concurrent downloads and shutdown on each desktop OS. Include a destination on a different volume.

## Initial review environment, before implementation

A temporary-directory model reproduced the label collision and replacement behavior on the local filesystem. It did not run the application. All 18 tests in an existing LAPI executable passed, but source files are newer than that executable. Cargo was unavailable and the cached desktop executable could not load libgstgl-1.0.so.0. Current-source tests, hardware sessions and cross-platform behavior remain unverified.
