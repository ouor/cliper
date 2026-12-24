//! Batch queue: many VODs / recordings processed one after another, unattended
//! ("paste links, go to sleep, review in the morning").
//!
//! Each entry creates (or reopens) its project and runs, in order, the steps
//! still missing up to `through`: audio → detection → (optionally) clips.
//! Entries run strictly sequentially so the network and GPU are never shared.

use crate::engine::LockExt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engine::{ApiError, Engine, Event};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum QueueThrough {
    /// audio + song detection (then review in the app)
    #[default]
    Detect,
    /// … + video, separation and mute suggestions for every enabled song
    Clips,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum QueueStatus {
    Waiting,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct QueueEntry {
    pub id: String,
    pub input: String,
    pub through: QueueThrough,
    pub status: QueueStatus,
    /// set once the project exists
    pub project_id: Option<String>,
    /// step being run ("project.create" | "audio.fetch" | "detect.run" | "clips.fetch")
    pub step: Option<String>,
    /// job id of the running step (for job.* progress)
    pub job_id: Option<String>,
    pub error: Option<ApiError>,
    pub added_at: String,
    pub finished_at: Option<String>,
    /// settings for a project this entry creates (partial `Settings`)
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub settings: Option<serde_json::Value>,
    /// detection parameters (None = defaults)
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub params: Option<crate::analysis::detect::Params>,
}

const QUEUE_FILE: &str = "queue.json";

impl Engine {
    pub fn queue(&self) -> Vec<QueueEntry> {
        self.queue.lk().clone()
    }

    /// Keep the queue in the projects folder, and go on with what an earlier
    /// run left (JB-11). Only `serve` does this: a one-off CLI run must not
    /// pick up the app's queue.
    pub fn queue_resume(self: &Arc<Self>) {
        let left: Vec<QueueEntry> = std::fs::read(self.queue_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        self.queue_saved.store(true, std::sync::atomic::Ordering::SeqCst);
        let left: Vec<QueueEntry> = left
            .into_iter()
            .filter(|e| !matches!(e.status, QueueStatus::Done | QueueStatus::Cancelled))
            .map(|e| match e.status {
                QueueStatus::Running => QueueEntry { status: QueueStatus::Waiting, step: None, job_id: None, ..e },
                _ => e,
            })
            .collect();
        if left.is_empty() {
            return;
        }
        self.queue.lk().splice(0..0, left);
        self.queue_changed();
        self.queue_wake.notify_one();
        self.ensure_queue_worker();
    }

    fn queue_path(&self) -> std::path::PathBuf {
        self.cfg.projects_root.join(QUEUE_FILE)
    }

    fn queue_changed(&self) {
        if self.queue_saved.load(std::sync::atomic::Ordering::SeqCst) {
            // under the lock, so an older snapshot never lands last
            let q = self.queue.lk();
            let r = serde_json::to_vec_pretty(&*q).map_err(std::io::Error::other).and_then(|b| crate::project::store::write_atomic(&self.queue_path(), &b));
            if let Err(e) = r {
                tracing::warn!("{QUEUE_FILE}: {e}");
            }
        }
        self.emit_event(Event::QueueChanged { queue: self.queue() });
    }

    fn queue_update(&self, id: &str, f: impl FnOnce(&mut QueueEntry)) {
        if let Some(e) = self.queue.lk().iter_mut().find(|e| e.id == id) {
            f(e);
        }
        self.queue_changed();
    }

    /// Append inputs (URLs / ids / local paths) and make sure the worker runs.
    pub fn queue_add(self: &Arc<Self>, inputs: Vec<String>, through: QueueThrough, settings: Option<serde_json::Value>, params: Option<crate::analysis::detect::Params>) -> Vec<QueueEntry> {
        let added: Vec<QueueEntry> = inputs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|input| QueueEntry {
                id: crate::project::new_id("q"),
                input,
                through,
                status: QueueStatus::Waiting,
                project_id: None,
                step: None,
                job_id: None,
                error: None,
                added_at: crate::project::now(),
                finished_at: None,
                settings: settings.clone(),
                params: params.clone(),
            })
            .collect();
        self.queue.lk().extend(added.iter().cloned());
        self.queue_changed();
        self.queue_wake.notify_one();
        self.ensure_queue_worker();
        added
    }

    /// Cancel a waiting entry, or the running one (cancels its current job).
    pub fn queue_cancel(&self, id: &str) -> bool {
        let mut job = None;
        let found = {
            let mut q = self.queue.lk();
            match q.iter_mut().find(|e| e.id == id) {
                Some(e) if e.status == QueueStatus::Waiting => {
                    e.status = QueueStatus::Cancelled;
                    true
                }
                Some(e) if e.status == QueueStatus::Running => {
                    job = e.job_id.clone();
                    e.status = QueueStatus::Cancelled;
                    true
                }
                _ => false,
            }
        };
        if let Some(j) = job {
            self.cancel(&j);
        }
        if found {
            self.queue_changed();
        }
        found
    }

    /// Remove finished / failed / cancelled entries.
    pub fn queue_clear(&self) {
        self.queue.lk().retain(|e| matches!(e.status, QueueStatus::Waiting | QueueStatus::Running));
        self.queue_changed();
    }

    fn ensure_queue_worker(self: &Arc<Self>) {
        if self.queue_worker.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let eng = self.clone();
        tokio::spawn(async move {
            loop {
                let next = {
                    let q = eng.queue.lk();
                    q.iter().find(|e| e.status == QueueStatus::Waiting).cloned()
                };
                let Some(entry) = next else {
                    eng.queue_wake.notified().await;
                    continue;
                };
                let qid = entry.id.clone();
                eng.queue_update(&qid, |e| e.status = QueueStatus::Running);
                // a panic fails this entry, not the whole queue (A-19)
                let res = {
                    use futures::FutureExt;
                    std::panic::AssertUnwindSafe(eng.run_queue_entry(&entry)).catch_unwind().await.unwrap_or_else(|_| Err(ApiError::new("INTERNAL", "the queue entry panicked")))
                };
                let cancelled = eng.queue.lk().iter().any(|e| e.id == qid && e.status == QueueStatus::Cancelled);
                eng.queue_update(&qid, |e| {
                    e.step = None;
                    e.job_id = None;
                    e.finished_at = Some(crate::project::now());
                    match (&res, cancelled) {
                        (_, true) => e.status = QueueStatus::Cancelled,
                        (Ok(()), _) => e.status = QueueStatus::Done,
                        (Err(err), _) => {
                            e.status = QueueStatus::Failed;
                            e.error = Some(err.clone());
                        }
                    }
                });
            }
        });
    }

    /// Start a job, waiting while another one of the project is in the way.
    async fn start_when_free(&self, is_cancelled: &impl Fn() -> bool, start: impl Fn() -> Result<String, ApiError>) -> Result<String, ApiError> {
        loop {
            match start() {
                Err(e) if e.code == "BUSY" && !is_cancelled() => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
                Err(e) if e.code == "BUSY" => return Err(ApiError::new("CANCELLED", "cancelled")),
                r => return r,
            }
        }
    }

    async fn run_queue_entry(self: &Arc<Self>, entry: &QueueEntry) -> Result<(), ApiError> {
        let (qid, through) = (entry.id.as_str(), entry.through);
        // (a cancelled entry may already have been cleared from the list, A-12)
        let is_cancelled = || !self.queue.lk().iter().any(|e| e.id == qid && e.status == QueueStatus::Running);
        self.queue_update(qid, |e| e.step = Some("project.create".into()));
        let mut p = self.create(&entry.input).await?;
        // the app's defaults, for a project nobody has worked on yet (JA-07)
        if let Some(patch) = entry.settings.as_ref().and_then(|v| v.as_object()).filter(|_| p.audio.is_none()) {
            let mut v = serde_json::to_value(&p.settings).map_err(|e| ApiError::new("INTERNAL", e))?;
            if let Some(o) = v.as_object_mut() {
                o.extend(patch.clone());
            }
            let s = serde_json::from_value(v).map_err(|e| ApiError::new("INVALID_PARAMS", e))?;
            p = self.update_settings(&p.id, s).await?;
        }
        self.queue_update(qid, |e| e.project_id = Some(p.id.clone()));
        if is_cancelled() {
            return Ok(());
        }

        // record the job, then re-check: a cancel that arrived while the job was
        // being started has to reach the job
        let step = |name: &str, job: String| {
            let (name, jc) = (name.to_string(), job.clone());
            self.queue_update(qid, move |e| {
                e.step = Some(name);
                e.job_id = Some(jc);
            });
            if is_cancelled() {
                self.cancel(&job);
            }
        };
        if p.audio.is_none() {
            let j = self.start_when_free(&is_cancelled, || self.job_fetch_audio(&p.id)).await?;
            step("audio.fetch", j.clone());
            self.wait_job(&j).await?;
        }
        if is_cancelled() {
            return Ok(());
        }
        if self.get(&p.id)?.detection.is_none() {
            let j = self.start_when_free(&is_cancelled, || self.job_detect(&p.id, entry.params.clone(), false)).await?;
            step("detect.run", j.clone());
            self.wait_job(&j).await?;
        }
        if is_cancelled() || through == QueueThrough::Detect {
            return Ok(());
        }
        let p = self.get(&p.id)?;
        let sep: Vec<crate::ranges::Range> = p.stems.iter().map(|s| (s.start, s.end)).collect();
        if p.songs.iter().any(|s| s.enabled && !crate::ranges::covers(&sep, (s.start, s.end), 0.05)) {
            let j = self.start_when_free(&is_cancelled, || self.job_fetch_clips_with(&p.id, None, crate::video::store::Priority::Batch)).await?;
            step("clips.fetch", j.clone());
            let r = self.wait_job(&j).await?;
            // part of the video didn't arrive: not "done" (JB-12)
            if r["video_failed"].as_array().is_some_and(|a| !a.is_empty()) {
                return Err(ApiError::new("VIDEO_MISSING", "part of the video could not be fetched"));
            }
        }
        Ok(())
    }
}
