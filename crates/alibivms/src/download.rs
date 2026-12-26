//! Clip export: each job pulls the range over RTSP replay, remuxes it to MP4 without
//! re-encoding video, and moves the result into the user's download folder. Several cameras
//! become one zip with an MP4 per camera.

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use lapi::Stream;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncBufReadExt, process::Command, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::files::move_exclusive;
use crate::sites::{Site, Sites, now};

/// Below this an output file holds no usable video.
const MIN_SIZE: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Ready,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelProgress {
    pub channel: u32,
    pub name: String,
    /// 0.0 – 1.0
    pub progress: f32,
    pub done: bool,
    pub error: Option<String>,
    /// The clip was saved but holds less than was asked for (the pull was cut short, or the
    /// recording ends before the range does).
    pub warning: Option<String>,
    /// Pull rate as a multiple of real time, while running.
    pub speed: Option<f32>,
}

/// One MP4 inside a finished zip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZipEntry {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub id: Uuid,
    pub site: String,
    pub site_name: String,
    pub begin: i64,
    pub end: i64,
    pub stream: Stream,
    pub status: Status,
    #[serde(skip)]
    pub phase: &'static str,
    pub channels: Vec<ChannelProgress>,
    pub error: Option<String>,
    /// Final location once ready.
    pub path: Option<PathBuf>,
    pub size: Option<u64>,
    /// Length of the saved video (the first camera's, for a zip).
    pub duration: Option<f64>,
    /// Frame grab of the (first) clip, in the cache folder.
    pub thumb: Option<PathBuf>,
    /// Contents when the output is a zip.
    pub entries: Vec<ZipEntry>,
    pub created: i64,
}

pub struct Job {
    view: Mutex<JobView>,
    dir: PathBuf,
    req: Request,
    cancel: CancellationToken,
    publication: AtomicU8,
}

const ACTIVE: u8 = 0;
const CANCELLED: u8 = 1;
const PUBLISHING: u8 = 2;

impl Job {
    fn cancel(&self) -> bool {
        if self
            .publication
            .compare_exchange(ACTIVE, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.cancel.cancel();
        true
    }

    pub fn view(&self) -> JobView {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn update(&self, f: impl FnOnce(&mut JobView)) {
        f(&mut self.view.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// Runs `fut` unless the job is cancelled first. Only for steps that leave nothing behind
    /// when dropped half-way (requests, child processes with `kill_on_drop`).
    async fn until_cancelled<T>(
        &self,
        fut: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        match self.cancel.run_until_cancelled(fut).await {
            Some(r) => r,
            None => bail!("cancelled"),
        }
    }
}

#[derive(Clone)]
pub struct Downloads {
    workers: Arc<Mutex<Option<Vec<tokio::task::JoinHandle<()>>>>>,
    history: PathBuf,
    restored: Arc<Mutex<HashMap<Uuid, JobView>>>,
    jobs: Arc<Mutex<HashMap<Uuid, Arc<Job>>>>,
    root: PathBuf,
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    thumbs: PathBuf,
}

#[derive(Clone)]
pub struct Request {
    pub site: String,
    /// Folder the finished file is moved into.
    pub dest: PathBuf,
    pub channels: Vec<u32>,
    /// How each camera is shown in the app (its local name, if any); used for progress rows
    /// and file names. Cameras missing here fall back to the NVR's channel name.
    pub names: HashMap<u32, String>,
    pub begin: i64,
    pub end: i64,
    pub stream: Stream,
    /// RTSP `Scale` to pull at.
    pub scale: u32,
}

impl Downloads {
    pub fn new(root: PathBuf, ffmpeg: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        recover_parts(&root)?;
        let ffprobe = sibling(&ffmpeg, &format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
        let history = root.with_file_name("download-history");
        let thumbs = dirs::cache_dir()
            .unwrap_or_else(|| root.join("cache"))
            .join("alibivms")
            .join("clips");
        let restored = Arc::new(Mutex::new(load_history(&history, &thumbs)));
        Ok(Self {
            history,
            restored,
            workers: Arc::new(Mutex::new(Some(Vec::new()))),
            jobs: Arc::default(),
            root,
            ffmpeg,
            ffprobe,
            thumbs,
        })
    }

    pub fn get(&self, id: Uuid) -> Option<Arc<Job>> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    pub fn list(&self) -> Vec<JobView> {
        let mut v: Vec<_> = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|j| j.view())
            .collect();
        v.extend(
            self.restored
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned(),
        );
        v.sort_by_key(|j| std::cmp::Reverse(j.created));
        v
    }

    pub async fn start(&self, sites: &Sites, mut req: Request) -> anyhow::Result<JobView> {
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let workers = workers.as_mut().context("downloads are shutting down")?;
        workers.retain(|w| !w.is_finished());
        let mut seen = std::collections::HashSet::new();
        req.channels.retain(|id| seen.insert(*id));
        anyhow::ensure!(
            !req.channels.is_empty() && req.end > req.begin,
            "invalid clip range or camera selection"
        );
        let site = sites.get(&req.site).context("unknown site")?;
        let scale = req.scale.max(1);
        let id = Uuid::new_v4();
        let mut channels = Vec::new();
        for ch in &req.channels {
            let name = match req.names.get(ch) {
                Some(n) => n.clone(),
                None => site
                    .channel(*ch)
                    .map(|c| c.name)
                    .unwrap_or_else(|| format!("Channel {ch}")),
            };
            channels.push(ChannelProgress {
                channel: *ch,
                name,
                progress: 0.0,
                done: false,
                error: None,
                warning: None,
                speed: None,
            });
        }
        let job = Arc::new(Job {
            view: Mutex::new(JobView {
                id,
                site_name: site.cfg.name.clone(),
                site: req.site.clone(),
                begin: req.begin,
                end: req.end,
                stream: req.stream,
                status: Status::Queued,
                phase: "queued",
                channels,
                error: None,
                path: None,
                size: None,
                duration: None,
                thumb: None,
                entries: Vec::new(),
                created: now(),
            }),
            dir: self.root.join(id.to_string()),
            req,
            cancel: CancellationToken::new(),
            publication: AtomicU8::new(ACTIVE),
        });
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, job.clone());
        let this = self.clone();
        let j = job.clone();
        // `run` notices cancellation itself rather than being dropped mid-way, so the file
        // copies and the zip writer it runs on blocking threads are over before the job dir goes.
        workers.push(tokio::spawn(async move {
            match this.run(&site, &j, scale).await {
                Ok(()) => {
                    let mut view = j.view();
                    view.status = Status::Ready;
                    let history = this.history.clone();
                    let saved = tokio::task::spawn_blocking(move || save_history(&history, &view)).await;
                    if !matches!(saved, Ok(Ok(()))) {
                        tracing::warn!("could not save download history");
                    }
                    j.update(|v| v.status = Status::Ready);
                    this.prune_finished();
                }
                Err(_) if j.cancel.is_cancelled() => {
                    j.update(|v| v.status = Status::Cancelled);
                    let _ = tokio::fs::remove_dir_all(&j.dir).await;
                    this.prune_finished();
                }
                Err(e) => {
                    tracing::warn!(job = %j.view().id, error = %format!("{e:#}"), "download failed");
                    j.update(|v| {
                        v.status = Status::Failed;
                        v.error = Some(format!("{e:#}"));
                    });
                    let _ = tokio::fs::remove_dir_all(&j.dir).await;
                    this.prune_finished();
                }
            }
        }));
        Ok(job.view())
    }

    pub fn cancel(&self, id: Uuid) -> bool {
        self.get(id).is_some_and(|j| j.cancel())
    }

    pub fn active_count(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|j| {
                matches!(
                    j.view.lock().unwrap_or_else(|e| e.into_inner()).status,
                    Status::Running | Status::Queued
                )
            })
            .count()
    }

    pub async fn shutdown(&self) {
        for job in self.jobs.lock().unwrap_or_else(|e| e.into_inner()).values() {
            job.cancel();
        }
        loop {
            let next = self
                .workers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                .and_then(|w| w.pop());
            let Some(worker) = next else { break };
            if let Err(e) = worker.await {
                tracing::warn!(%e, "download worker failed");
            }
        }
        *self.workers.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Stops download workers that did not finish during [`Self::shutdown`].
    pub fn abort_workers(&self) {
        if let Some(workers) = self
            .workers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            for worker in workers.drain(..) {
                worker.abort();
            }
        }
    }

    /// The request a job was started from, so a failed or cancelled one can be queued again.
    pub fn request(&self, id: Uuid) -> Option<Request> {
        self.get(id).map(|j| j.req.clone())
    }

    /// Forgets one finished job; the saved file stays.
    pub fn remove(&self, id: Uuid) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs
            .get(&id)
            .is_some_and(|j| matches!(j.view().status, Status::Queued | Status::Running))
        {
            return;
        }
        if jobs.remove(&id).is_some()
            || self
                .restored
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id)
                .is_some()
        {
            let _ = std::fs::remove_file(self.thumbs.join(format!("{id}.png")));
            let _ = std::fs::remove_file(self.history.join(format!("{id}.json")));
        }
    }

    /// Forgets finished jobs (the files themselves stay where they were saved).
    pub fn clear_finished(&self) {
        for v in self.list() {
            if !matches!(v.status, Status::Queued | Status::Running) {
                self.remove(v.id);
            }
        }
    }

    /// Drops the oldest finished jobs from memory. History on disk still restores up to 100.
    fn prune_finished(&self) {
        const KEEP: usize = 100;
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut finished: Vec<_> = jobs
            .iter()
            .filter(|(_, j)| !matches!(j.view().status, Status::Queued | Status::Running))
            .map(|(id, j)| (*id, j.view().created))
            .collect();
        if finished.len() <= KEEP {
            return;
        }
        finished.sort_by_key(|(_, created)| *created);
        let drop = finished.len() - KEEP;
        for (id, _) in finished.into_iter().take(drop) {
            jobs.remove(&id);
        }
    }

    async fn run(&self, site: &Site, job: &Job, scale: u32) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&job.dir).await?;
        let view = job.view();
        let mut outputs = Vec::new();
        for (idx, ch) in view.channels.iter().enumerate() {
            job.update(|v| v.phase = "waiting for recorder");
            let _slot = job
                .until_cancelled(async { Ok(site.download_slots.acquire().await?) })
                .await?;
            job.update(|v| {
                v.status = Status::Running;
                v.phase = "capturing";
            });
            let out = job
                .dir
                .join(clip_name(&site.cfg.id, ch.channel, &ch.name, view.begin));
            let r = self
                .pull_channel(
                    site,
                    job,
                    idx,
                    ch.channel,
                    view.begin,
                    view.end,
                    view.stream,
                    scale,
                    &out,
                )
                .await;
            match r {
                Ok(()) => {
                    job.update(|v| {
                        v.channels[idx].progress = 1.0;
                        v.channels[idx].done = true;
                    });
                    outputs.push(out);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    job.update(|v| {
                        v.channels[idx].error = Some(msg.clone());
                        v.channels[idx].done = true;
                    });
                    if view.channels.len() == 1 {
                        return Err(e);
                    }
                }
            }
        }
        if outputs.is_empty() {
            bail!("no camera produced video for that range");
        }
        if job.cancel.is_cancelled() {
            bail!("cancelled");
        }
        // Describe the clip while the MP4s are still loose; a missing thumbnail is not an error.
        job.update(|v| v.phase = "inspecting clip");
        let duration = self.probe_duration(&outputs[0], &job.cancel).await.ok();
        let thumb = self.thumbs.join(format!("{}.png", view.id));
        let thumb = self
            .grab_frame(&outputs[0], &thumb, duration.unwrap_or(0.0), &job.cancel)
            .await
            .ok()
            .map(|()| thumb);
        let mut entries = Vec::new();
        if outputs.len() > 1 {
            for o in &outputs {
                let size = tokio::fs::metadata(o).await.map(|m| m.len()).unwrap_or(0);
                entries.push(ZipEntry {
                    name: o.file_name().unwrap().to_string_lossy().into_owned(),
                    size,
                });
            }
        }
        job.update(|v| {
            v.duration = duration;
            v.thumb = thumb;
            v.entries = entries;
        });
        let file = if outputs.len() == 1 {
            outputs.pop().unwrap()
        } else {
            job.update(|v| v.phase = "creating ZIP");
            let zip_path = job.dir.join(format!(
                "{}_{}_{}cams.zip",
                sanitize(&site.cfg.id),
                stamp(view.begin),
                outputs.len()
            ));
            let (zp, cancel) = (zip_path.clone(), job.cancel.clone());
            tokio::task::spawn_blocking(move || write_zip(&zp, &outputs, &cancel)).await??;
            zip_path
        };
        let size = tokio::fs::metadata(&file).await?.len();
        job.update(|v| v.phase = "saving");
        let dest = &job.req.dest;
        tokio::fs::create_dir_all(dest)
            .await
            .with_context(|| format!("creating {}", dest.display()))?;
        let job_copy = self.get(view.id).context("missing download")?;
        let final_path = tokio::task::spawn_blocking(move || publish(&file, &job_copy)).await??;
        let _ = tokio::fs::remove_dir_all(&job.dir).await;
        job.update(|v| {
            v.path = Some(final_path);
            v.size = Some(size);
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn pull_channel(
        &self,
        site: &Site,
        job: &Job,
        idx: usize,
        channel: u32,
        begin: i64,
        end: i64,
        stream: Stream,
        scale: u32,
        out: &Path,
    ) -> anyhow::Result<()> {
        let duration = (end - begin) as f64;
        let url = job
            .until_cancelled(async {
                Ok(site.client.record_url(channel, begin, end, stream).await?)
            })
            .await?;
        let raw = out.with_extension("mkv");

        // Pull at `scale`; fall back to real time only if the NVR sends nothing usable that way.
        // Once something is on disk it is kept: starting over would most likely stop at the same
        // place, and the user can see what was saved.
        let mut scale = scale;
        let (warning, captured) = loop {
            let media = job
                .until_cancelled(site.media(url.clone(), Some(scale), true))
                .await?;
            let c = self
                .capture(&media.url, &raw, duration, &job.cancel, |p, s| {
                    job.update(|v| {
                        v.channels[idx].progress = p * 0.95;
                        v.channels[idx].speed = s;
                    })
                })
                .await?;
            if job.cancel.is_cancelled() {
                bail!("cancelled");
            }
            match c.verdict(duration) {
                Ok(w) => break (w, c.secs),
                Err(e) if scale > 1 => {
                    tracing::warn!(channel, scale, error = %e, "fast pull got nothing, retrying at real time");
                    scale = 1;
                }
                Err(e) => bail!("{e}"),
            }
        };
        if let Some(w) = &warning {
            tracing::warn!(channel, warning = %w, "clip saved with less than asked");
        }
        job.update(|v| {
            v.channels[idx].speed = None;
            v.channels[idx].warning = warning;
        });
        job.update(|v| v.phase = "remuxing");
        self.finalize(&raw, out, &job.cancel).await?;
        job.update(|v| v.phase = "checking saved video");
        let checked = match self.verify_clip(out, captured, &job.cancel).await {
            Ok(warning) => warning,
            Err(e) if job.cancel.is_cancelled() => return Err(e),
            // A player on another machine may support a codec that our verifier cannot decode.
            Err(e) => Some(format!("Unverified clip: {e}")),
        };
        if let Some(warning) = checked {
            job.update(|v| v.channels[idx].warning = Some(warning));
        }
        let _ = tokio::fs::remove_file(&raw).await;
        Ok(())
    }

    /// Copies the replay stream into a Matroska file, which takes any codec the NVR sends.
    /// `progress` gets the fraction done and the pull rate (× real time) once per ffmpeg report.
    /// Returns what ffmpeg left behind, however it stopped; only failing to run it is an error.
    async fn capture(
        &self,
        input: &str,
        raw: &Path,
        duration: f64,
        cancel: &CancellationToken,
        progress: impl Fn(f32, Option<f32>),
    ) -> anyhow::Result<Captured> {
        let dir = raw.parent().context("clip working folder")?;
        let mut pull = crate::rtsp_pull::start(input, dir, cancel).await?;
        pull.release_ports();
        let mut cmd = tool(&self.ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-nostats",
            "-y",
        ])
        .args([
            "-protocol_whitelist",
            "file,udp,rtp",
            "-rw_timeout",
            "15000000",
            "-i",
        ])
        .arg(&pull.sdp)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-c",
            "copy",
            "-t",
            &format!("{duration:.3}"),
        ])
        .args(["-progress", "pipe:1", "-f", "matroska"])
        .arg(raw)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        let mut child = cmd.spawn().context("starting ffmpeg")?;
        pull.play(cancel).await?;
        let _process = ProcessGuard::new();
        let _pull = pull;
        let stderr = child.stderr.take().unwrap();
        let errors = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            let mut last = Vec::new();
            while let Ok(Some(l)) = lines.next_line().await {
                tracing::debug!("ffmpeg: {}", redact_url(&l));
                last.push(l);
                if last.len() > 5 {
                    last.remove(0);
                }
            }
            last.join("; ")
        });
        let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        // Until the pull rate is known, allow for the NVR ignoring `Scale` and sending at real
        // time; after a few reports the budget follows the rate actually seen.
        let mut deadline = Instant::now() + Duration::from_secs_f64(duration * 1.5 + 60.0);
        let hard_deadline = deadline;
        let stall = Duration::from_secs(30);
        let mut last_progress = Instant::now();
        let (mut secs, mut speed, mut reports) = (0.0f64, None, 0u32);
        let mut stopped = None;
        loop {
            let line = tokio::select! {
                l = tokio::time::timeout_at(deadline.min(last_progress + stall), lines.next_line()) => l,
                _ = cancel.cancelled() => {
                    stopped = Some("cancelled".to_string());
                    break;
                }
            };
            match line {
                Err(_) => {
                    stopped = Some(
                        if Instant::now() >= deadline {
                            "pull fell far behind its rate"
                        } else {
                            "NVR stopped sending video"
                        }
                        .to_string(),
                    );
                    break;
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => return Err(e.into()),
                Ok(Ok(Some(l))) => match progress_line(&l) {
                    Some(Progress::Time(t)) => {
                        if t.is_finite() && t > secs {
                            last_progress = Instant::now();
                            secs = t;
                        }
                    }
                    Some(Progress::Speed(s)) => speed = s,
                    Some(Progress::Report) => {
                        reports += 1;
                        progress((secs / duration).clamp(0.0, 1.0) as f32, speed);
                        if reports >= 3
                            && let Some(s) = speed
                        {
                            let budget = (duration - secs).max(0.0) / s as f64 * 2.0 + 30.0;
                            deadline = hard_deadline.min(
                                Instant::now()
                                    + Duration::from_secs_f64(budget.min(duration * 1.5 + 60.0)),
                            );
                        }
                    }
                    None => {}
                },
            }
        }
        if stopped.is_some() {
            let _ = child.start_kill();
        }
        let status = tokio::select! {
            r = child.wait() => r?,
            _ = cancel.cancelled() => {
                stopped = Some("cancelled".into());
                let _ = child.start_kill();
                child.wait().await?
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                stopped = Some("ffmpeg did not exit".into());
                let _ = child.start_kill();
                child.wait().await?
            }
        };
        let stderr = errors.await.unwrap_or_default();
        let size = tokio::fs::metadata(raw).await.map(|m| m.len()).unwrap_or(0);
        let clean = status.success() && stopped.is_none();
        Ok(Captured {
            secs,
            size,
            clean,
            reason: stopped.unwrap_or_else(|| format!("ffmpeg failed: {stderr}")),
            stderr,
        })
    }

    /// Remuxes to MP4: video copied, audio converted to AAC (MP4 cannot carry G.711), H.265
    /// tagged `hvc1` so Apple players accept it, and the index moved to the front.
    async fn finalize(
        &self,
        raw: &Path,
        out: &Path,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let codec = self.probe_codec(raw, cancel).await.unwrap_or_default();
        let mut cmd = tool(&self.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
            .arg(raw)
            .args([
                "-map", "0:v:0", "-map", "0:a:0?", "-c:v", "copy", "-c:a", "aac", "-b:a", "64k",
            ]);
        if codec == "hevc" {
            cmd.args(["-tag:v", "hvc1"]);
        }
        cmd.args(["-movflags", "+faststart", "-f", "mp4"])
            .arg(out)
            .kill_on_drop(true);
        let o = run_tool(&mut cmd, cancel, 1800).await?;
        if !o.status.success() {
            bail!(
                "remux failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Ok(())
    }

    // Decode one frame near each end. A successful remux alone does not prove there is video.
    async fn verify_clip(
        &self,
        file: &Path,
        captured: f64,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Option<String>> {
        let duration = self
            .probe_duration(file, cancel)
            .await
            .context("checking clip duration")?;
        for at in [0.0, (duration - 2.0).max(0.0)] {
            let o = run_tool(
                tool(&self.ffmpeg)
                    .args(["-v", "error", "-nostdin", "-ss", &format!("{at:.3}"), "-i"])
                    .arg(file)
                    .args([
                        "-map",
                        "0:v:0",
                        "-frames:v",
                        "1",
                        "-vf",
                        "scale=16:16",
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "gray",
                        "pipe:1",
                    ]),
                cancel,
                30,
            )
            .await?;
            if !o.status.success() || o.stdout.len() != 256 {
                if at == 0.0 {
                    bail!("cannot decode the first video frame");
                }
                return Ok(Some("Could not decode the end of the clip".into()));
            }
            if duration <= 2.0 {
                break;
            }
        }
        Ok((captured - duration > 2.0).then(|| {
            format!(
                "Final clip is {} shorter than the capture",
                clock(captured - duration)
            )
        }))
    }

    async fn probe_duration(&self, file: &Path, cancel: &CancellationToken) -> anyhow::Result<f64> {
        let o = run_tool(
            tool(&self.ffprobe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(file),
            cancel,
            15,
        )
        .await?;
        anyhow::ensure!(o.status.success(), "ffprobe rejected the clip");
        let duration: f64 = String::from_utf8_lossy(&o.stdout).trim().parse()?;
        anyhow::ensure!(
            duration.is_finite() && duration > 0.0,
            "invalid clip duration"
        );
        Ok(duration)
    }

    /// Writes one frame (a second in, or mid-clip if shorter) as a 160×90 PNG, cropped to fill.
    async fn grab_frame(
        &self,
        clip: &Path,
        png: &Path,
        duration: f64,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        if let Some(d) = png.parent() {
            tokio::fs::create_dir_all(d).await?;
        }
        let at = (duration / 2.0).min(1.0);
        let o = run_tool(
            tool(&self.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-y",
                    "-ss",
                    &format!("{at:.3}"),
                    "-i",
                ])
                .arg(clip)
                .args([
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=160:90:force_original_aspect_ratio=increase,crop=160:90",
                ])
                .arg(png)
                .kill_on_drop(true),
            cancel,
            15,
        )
        .await?;
        if !o.status.success() {
            bail!(
                "frame grab failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Ok(())
    }

    async fn probe_codec(&self, file: &Path, cancel: &CancellationToken) -> anyhow::Result<String> {
        let o = run_tool(
            tool(&self.ffprobe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=codec_name",
                    "-of",
                    "csv=p=0",
                ])
                .arg(file),
            cancel,
            15,
        )
        .await?;
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    }
}

/// What one ffmpeg run left on disk.
struct Captured {
    /// Media seconds written, per ffmpeg's last progress report.
    secs: f64,
    size: u64,
    /// ffmpeg finished on its own: the range was reached, or the recording ended first.
    clean: bool,
    /// Why it stopped otherwise: ours (stall, budget, cancel) or ffmpeg's exit with its stderr.
    reason: String,
    stderr: String,
}

impl Captured {
    /// Whether the file is worth keeping, and what to tell the user: nothing usable is an
    /// error (the caller may retry); an interrupted pull keeps what it got with a warning; a
    /// clean finish well short of `wanted` seconds means the recording ends early.
    fn verdict(&self, wanted: f64) -> Result<Option<String>, String> {
        if self.size < MIN_SIZE || self.secs <= 0.0 {
            return Err(match (self.clean, self.stderr.is_empty()) {
                (false, _) => self.reason.clone(),
                (true, true) => "no video recorded in that range".into(),
                (true, false) => format!("no video recorded in that range ({})", self.stderr),
            });
        }
        let (got, all) = (clock(self.secs), clock(wanted));
        if !self.clean {
            Ok(Some(format!(
                "stopped early, {got} of {all} saved: {}",
                self.reason
            )))
        } else if wanted - self.secs > (wanted * 0.05).max(5.0) {
            Ok(Some(format!(
                "recording is shorter than the range: {got} of {all} saved"
            )))
        } else {
            Ok(None)
        }
    }
}

/// One line of ffmpeg's `-progress` output that matters.
enum Progress {
    /// `out_time_us=`, as seconds.
    Time(f64),
    /// `speed=`, `None` while ffmpeg has no estimate.
    Speed(Option<f32>),
    /// `progress=`: the end of one report.
    Report,
}

fn progress_line(l: &str) -> Option<Progress> {
    if let Some(us) = l.strip_prefix("out_time_us=") {
        return us
            .trim()
            .parse::<f64>()
            .ok()
            .map(|us| Progress::Time((us / 1e6).max(0.0)));
    }
    if let Some(v) = l.strip_prefix("speed=") {
        return Some(Progress::Speed(parse_speed(v)));
    }
    l.starts_with("progress=").then_some(Progress::Report)
}

/// ffmpeg's `speed=2.03x` value; `N/A` while it has no estimate.
fn parse_speed(v: &str) -> Option<f32> {
    v.trim()
        .trim_end_matches('x')
        .parse()
        .ok()
        .filter(|s: &f32| s.is_finite() && *s > 0.0)
}

/// `1:02:03` or `4:05`.
fn clock(secs: f64) -> String {
    let s = secs.round().max(0.0) as i64;
    match (s / 3600, s % 3600 / 60, s % 60) {
        (0, m, sec) => format!("{m}:{sec:02}"),
        (h, m, sec) => format!("{h}:{m:02}:{sec:02}"),
    }
}

/// The first, human part of an error chain (`ffmpeg failed: <stderr>` → `ffmpeg failed`).
pub fn short_reason(err: &str) -> String {
    let first = err.lines().next().unwrap_or_default();
    let head = first.split(": ").next().unwrap_or(first);
    let head = head.split(" (").next().unwrap_or(head).trim();
    let mut s: String = head.chars().take(80).collect();
    if s.len() < head.len() {
        s.push('…');
    }
    s
}

/// The ffmpeg shipped next to the app in a release bundle, else whichever one is on `PATH`.
pub fn ffmpeg_path() -> PathBuf {
    let name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join(&name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| which(&name).unwrap_or_else(|| name.into()))
}

/// Resolves `name` on `PATH` to an absolute file, so a later `PATH` change cannot swap the tool.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
}

static PROCESSES: AtomicUsize = AtomicUsize::new(0);

pub fn process_count() -> usize {
    PROCESSES.load(Ordering::Relaxed)
}

struct ProcessGuard;

impl ProcessGuard {
    fn new() -> Self {
        PROCESSES.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        PROCESSES.fetch_sub(1, Ordering::Relaxed);
    }
}

// Drain both pipes concurrently and reap the child before its working files are removed.
async fn run_tool(
    cmd: &mut Command,
    cancel: &CancellationToken,
    seconds: u64,
) -> anyhow::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _process = ProcessGuard::new();
    let mut out = child.stdout.take().unwrap().take(1024 * 1024);
    let mut err = child.stderr.take().unwrap().take(1024 * 1024);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let wait = async {
        let read_out = async {
            out.read_to_end(&mut stdout).await?;
            tokio::io::copy(&mut out.into_inner(), &mut tokio::io::sink()).await
        };
        let read_err = async {
            err.read_to_end(&mut stderr).await?;
            tokio::io::copy(&mut err.into_inner(), &mut tokio::io::sink()).await
        };
        let (status, _, _) = tokio::try_join!(child.wait(), read_out, read_err)?;
        Ok::<_, std::io::Error>(status)
    };
    let reason = tokio::select! {
        r = wait => match r {
            Ok(status) => return Ok(std::process::Output { status, stdout, stderr }),
            Err(e) => e.to_string(),
        },
        _ = cancel.cancelled() => "cancelled".into(),
        _ = tokio::time::sleep(Duration::from_secs(seconds)) => "media tool timed out".into(),
    };
    let _ = child.kill().await;
    bail!("{reason}")
}

/// On Windows, avoid opening a console window for every tool invocation.
fn tool(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

fn sibling(ffmpeg: &Path, name: &str) -> PathBuf {
    match ffmpeg.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => name.into(),
    }
}

fn save_history(dir: &Path, view: &JobView) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut saved = view.clone();
    // Keep only a summary of failures. Raw tool output can contain private URLs.
    for channel in &mut saved.channels {
        if channel.error.is_some() {
            channel.error = Some("Camera export failed".into());
        }
        if channel.warning.is_some() {
            channel.warning = Some("Clip may be incomplete".into());
        }
    }
    crate::config::write_private(
        &dir.join(format!("{}.json", view.id)),
        &serde_json::to_vec(&saved)?,
    )
}

fn load_history(dir: &Path, thumbs: &Path) -> HashMap<Uuid, JobView> {
    let mut views = Vec::new();
    for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json")
            || !file.metadata().is_ok_and(|m| m.len() <= 1024 * 1024)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(mut v) = serde_json::from_slice::<JobView>(&bytes) else {
            continue;
        };
        if v.status != Status::Ready
            || v.channels.is_empty()
            || v.path.is_none()
            || path != dir.join(format!("{}.json", v.id))
        {
            continue;
        }
        v.thumb = Some(thumbs.join(format!("{}.png", v.id))).filter(|t| t.is_file());
        views.push(v);
    }
    views.sort_by_key(|v| std::cmp::Reverse(v.created));
    for old in views.iter().skip(100) {
        let _ = std::fs::remove_file(dir.join(format!("{}.json", old.id)));
        let _ = std::fs::remove_file(thumbs.join(format!("{}.png", old.id)));
    }
    views.into_iter().take(100).map(|v| (v.id, v)).collect()
}

fn clip_name(site: &str, channel: u32, label: &str, begin: i64) -> String {
    format!(
        "{}_ch{}_{}_{}.mp4",
        sanitize(site),
        channel,
        sanitize(label),
        stamp(begin)
    )
}

// Only remove a partial file whose UUID matches an abandoned working directory.
fn recover_parts(root: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(root)?.flatten() {
        if let Ok(id) = Uuid::parse_str(&e.file_name().to_string_lossy()) {
            if let Ok(bytes) = std::fs::read(e.path().join("destination.json"))
                && let Ok(dest) = serde_json::from_slice::<PathBuf>(&bytes)
            {
                let _ = std::fs::remove_file(part_path(&dest, id));
            }
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    Ok(())
}

fn part_path(dest: &Path, id: Uuid) -> PathBuf {
    dest.join(format!(".alibivms-{id}.part"))
}

fn publish(file: &Path, job: &Job) -> anyhow::Result<PathBuf> {
    let dest = &job.req.dest;
    let target = dest.join(file.file_name().unwrap());
    let part = part_path(dest, job.view().id);
    if job.cancel.is_cancelled() {
        bail!("cancelled");
    }
    std::fs::write(job.dir.join("destination.json"), serde_json::to_vec(dest)?)?;
    // Stage beside the destination. A same-volume rename moves only our own job file.
    match move_exclusive(file, &part) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            let mut output = std::fs::File::create_new(&part)?;
            if let Err(e) = copy_file(file, &mut output, &job.cancel) {
                drop(output);
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
        }
        Err(e) => return Err(e.into()),
    }
    let result = if job
        .publication
        .compare_exchange(ACTIVE, PUBLISHING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        publish_unique(&part, &target).with_context(|| format!("saving to {}", target.display()))
    } else {
        Err(anyhow::anyhow!("cancelled"))
    };
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

fn publish_unique(part: &Path, target: &Path) -> std::io::Result<PathBuf> {
    let stem = target.file_stem().unwrap().to_string_lossy();
    let ext = target.extension().unwrap().to_string_lossy();
    let mut candidate = target.to_path_buf();
    for n in 2u64.. {
        match move_exclusive(part, &candidate) {
            Ok(()) => {
                crate::config::restrict_file(&candidate);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                candidate = target.with_file_name(format!("{stem} ({n}).{ext}"));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

pub fn redact_url(line: &str) -> String {
    let mut out = line.to_string();
    while let Some(start) = out.find("rtsp://") {
        let rest = &out[start..];
        let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
        out.replace_range(start..start + end, "rtsp://…");
        if end == 0 {
            break;
        }
    }
    out
}

pub fn sanitize(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    s.trim_matches('_').to_string()
}

/// `20261013T214500Z`
pub fn stamp(t: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|d| {
            d.format(time::macros::format_description!(
                "[year][month][day]T[hour][minute][second]Z"
            ))
            .ok()
        })
        .unwrap_or_else(|| t.to_string())
}

fn write_zip(path: &Path, files: &[PathBuf], cancel: &CancellationToken) -> anyhow::Result<()> {
    let mut z = zip::ZipWriter::new(std::fs::File::create(path)?);
    // Video is already compressed; storing avoids burning CPU for nothing.
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy();
        z.start_file(name, opts)?;
        let mut src = std::fs::File::open(f)?;
        pump(&mut src, &mut z, cancel)?;
        drop(src);
        std::fs::remove_file(f)?;
    }
    z.finish()?.flush()?;
    Ok(())
}

/// A plain copy on a blocking thread that gives up when the job is cancelled; the caller
/// removes `dst` on error.
fn copy_file(src: &Path, to: &mut std::fs::File, cancel: &CancellationToken) -> anyhow::Result<()> {
    let mut from = std::fs::File::open(src)?;
    pump(&mut from, to, cancel)?;
    to.flush()?;
    Ok(())
}

/// `std::io::copy` that checks `cancel` between chunks.
fn pump(
    from: &mut impl Read,
    to: &mut impl Write,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n])?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(stamp(1791942030), "20261014T014030Z");
        assert_eq!(sanitize("IP Camera 01"), "IP_Camera_01");
        assert_eq!(
            sibling(Path::new("/usr/bin/ffmpeg"), "ffprobe"),
            PathBuf::from("/usr/bin/ffprobe")
        );
        assert_eq!(
            sibling(Path::new("ffmpeg"), "ffprobe"),
            PathBuf::from("ffprobe")
        );
        assert_eq!(parse_speed("2.03x"), Some(2.03));
        assert_eq!(parse_speed("N/A"), None);
        assert_eq!(
            short_reason("ffmpeg failed: [rtsp] 404 Not Found"),
            "ffmpeg failed"
        );
        assert_eq!(
            short_reason("no video recorded in that range (x: y)"),
            "no video recorded in that range"
        );
        assert_eq!(
            short_reason("NVR stopped sending video"),
            "NVR stopped sending video"
        );
        assert_eq!(clock(65.0), "1:05");
        assert_eq!(clock(3723.4), "1:02:03");
    }

    #[test]
    fn progress_lines() {
        assert!(
            matches!(progress_line("out_time_us=1500000"), Some(Progress::Time(t)) if t == 1.5)
        );
        assert!(matches!(progress_line("out_time_us=-2000"), Some(Progress::Time(t)) if t == 0.0));
        assert!(progress_line("out_time_us=N/A").is_none());
        assert!(matches!(progress_line("speed=4.2x"), Some(Progress::Speed(Some(s))) if s == 4.2));
        assert!(matches!(
            progress_line("speed=N/A"),
            Some(Progress::Speed(None))
        ));
        assert!(matches!(
            progress_line("progress=continue"),
            Some(Progress::Report)
        ));
        assert!(progress_line("frame=12").is_none());
    }

    #[test]
    fn verdicts() {
        let c = |secs, size, clean, reason: &str| Captured {
            secs,
            size,
            clean,
            reason: reason.into(),
            stderr: String::new(),
        };
        // Nothing usable: an error, whatever ffmpeg said.
        assert_eq!(
            c(0.0, 0, false, "ffmpeg failed: 404").verdict(600.0),
            Err("ffmpeg failed: 404".into())
        );
        assert_eq!(
            c(0.0, 0, true, "").verdict(600.0),
            Err("no video recorded in that range".into())
        );
        assert!(c(300.0, 500, true, "").verdict(600.0).is_err());
        // Whole range, or a frame short of it.
        assert_eq!(c(599.0, 1 << 20, true, "").verdict(600.0), Ok(None));
        // The recording ends before the range does.
        let w = c(300.0, 1 << 20, true, "").verdict(600.0).unwrap().unwrap();
        assert!(
            w.starts_with("recording is shorter than the range: 5:00 of 10:00"),
            "{w}"
        );
        // Interrupted: kept, but said so.
        let w = c(300.0, 1 << 20, false, "NVR stopped sending video")
            .verdict(600.0)
            .unwrap()
            .unwrap();
        assert_eq!(
            w,
            "stopped early, 5:00 of 10:00 saved: NVR stopped sending video"
        );
    }

    #[test]
    fn cancelled_copy_stops() {
        let cancel = CancellationToken::new();
        let mut out = Vec::new();
        assert!(pump(&mut &b"abc"[..], &mut out, &cancel).is_ok());
        assert_eq!(out, b"abc");
        cancel.cancel();
        assert!(pump(&mut &b"abc"[..], &mut out, &cancel).is_err());
    }

    #[test]
    fn channel_identity_survives_zip() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let mut files = Vec::new();
        for (i, name) in ["Front Door", "Front/Door", "Front Door", "東", "西"]
            .iter()
            .enumerate()
        {
            let path = root.join(clip_name("site", i as u32, name, 1));
            std::fs::write(&path, [i as u8]).unwrap();
            files.push(path);
        }
        let archive = root.join("clips.zip");
        write_zip(&archive, &files, &CancellationToken::new()).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
            assert_eq!(zip.len(), files.len());
            for i in 0..files.len() {
                let mut data = Vec::new();
                zip.by_index(i).unwrap().read_to_end(&mut data).unwrap();
                assert_eq!(data, [i as u8]);
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_publication_preserves_all_files() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let target = root.join("clip.mp4");
        std::fs::write(&target, [0]).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for i in [1u8, 2] {
                let (target, barrier) = (&target, &barrier);
                let part = part_path(&root, Uuid::new_v4());
                scope.spawn(move || {
                    std::fs::write(&part, [i]).unwrap();
                    barrier.wait();
                    let out = publish_unique(&part, target).unwrap();
                    assert_eq!(std::fs::read(out).unwrap(), [i]);
                });
            }
        });
        assert_eq!(std::fs::read(target).unwrap(), [0]);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_only_removes_matching_partial() {
        let dest = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let root = dest.join("work");
        let id = Uuid::new_v4();
        let job = root.join(id.to_string());
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(
            job.join("destination.json"),
            serde_json::to_vec(&dest).unwrap(),
        )
        .unwrap();
        let partial = part_path(&dest, id);
        let other = part_path(&dest, Uuid::new_v4());
        std::fs::write(&partial, "partial").unwrap();
        std::fs::write(&other, "keep").unwrap();
        recover_parts(&root).unwrap();
        assert!(!partial.exists() && !job.exists());
        assert_eq!(std::fs::read_to_string(other).unwrap(), "keep");
        std::fs::remove_dir_all(dest).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancels_and_reaps_media_tool() {
        let cancel = CancellationToken::new();
        let mut cmd = tool(Path::new("/bin/sleep"));
        cmd.arg("30");
        let stop = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(run_tool(&mut cmd, &cancel, 2), stop);
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
    }

    #[test]
    fn history_round_trip_and_clear_preserve_export() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let d = Downloads::new(dir.join("work"), "ffmpeg".into()).unwrap();
        let id = Uuid::new_v4();
        let path = dir.join("clip.mp4");
        std::fs::write(&path, "video").unwrap();
        let view = JobView {
            id,
            site: "a".into(),
            site_name: "Site".into(),
            begin: 1,
            end: 5,
            stream: Stream::Main,
            status: Status::Ready,
            phase: "",
            error: None,
            path: Some(path.clone()),
            size: Some(5),
            duration: Some(4.0),
            thumb: None,
            entries: vec![],
            created: 1,
            channels: vec![ChannelProgress {
                channel: 1,
                name: "Door".into(),
                progress: 1.0,
                done: true,
                warning: Some("private URL".into()),
                error: None,
                speed: None,
            }],
        };
        save_history(&d.history, &view).unwrap();
        let restored = Downloads::new(dir.join("work"), "ffmpeg".into()).unwrap();
        assert_eq!(restored.list()[0].id, id);
        assert!(
            !restored.list()[0].channels[0]
                .warning
                .as_ref()
                .unwrap()
                .contains("private")
        );
        restored.clear_finished();
        assert!(load_history(&d.history, &d.thumbs).is_empty());
        assert!(path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg and FFprobe"]
    async fn verifies_real_mp4_and_detects_damage() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let d = Downloads::new(dir.join("work"), "ffmpeg".into()).unwrap();
        let clip = dir.join("test.mp4");
        let cancel = CancellationToken::new();
        let generated = run_tool(
            tool(&d.ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x120:rate=8",
                    "-t",
                    "4",
                    "-c:v",
                    "mpeg4",
                ])
                .arg(&clip),
            &cancel,
            30,
        )
        .await
        .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        assert!(d.verify_clip(&clip, 4.0, &cancel).await.unwrap().is_none());
        assert!(d.verify_clip(&clip, 15.0, &cancel).await.unwrap().is_some());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&clip)
            .unwrap()
            .set_len(1024)
            .unwrap();
        assert!(d.verify_clip(&clip, 4.0, &cancel).await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
