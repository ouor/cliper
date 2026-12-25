//! Project directory store.
//!
//! ```text
//! <root>/<project id>/
//!   project.json          state (atomic writes)
//!   raw.json              platform API responses (metadata sidecar `raw` layer)
//!   audio.aac             analysis audio (lossless ADTS)
//!   probs.bin             PANNs probabilities (CLPROBS1)
//!   overview.peaks        waveform peaks of the whole VOD
//!   video/                downloaded HLS segments + index.json (see `video::store`)
//!   stems/<span id>/      orig.wav, vocals.wav, *.peaks (see `StemSpan`)
//!   clips/<clip id>/      adopted from schema @1 projects (source.mp4, stems)
//!   cache/                audio windows, playable views
//!   exports/              rendered songs (unless settings.output_dir)
//! ```
//!
//! Every path stored in the project is relative to this folder, so the folder
//! can be moved as a whole.

use std::path::{Path, PathBuf};

use super::model::{Project, now};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("project {0} not found")]
    NotFound(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("corrupt project.json: {0}")]
    Json(#[from] serde_json::Error),
    /// written by a newer engine (schema version)
    #[error("project {0} was saved by a newer Cliper (schema @{1}); update Cliper to open it")]
    Newer(String, u32),
}

/// Projects living outside the projects folder (C2-2): other project roots
/// (e.g. the previous projects folder) and single project folders opened
/// from elsewhere. New projects are always created in `root`.
#[derive(Debug, Default)]
struct Extra {
    roots: Vec<PathBuf>,
    projects: Vec<PathBuf>,
    /// project id → its folder (outside `root`)
    index: std::collections::HashMap<String, PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub root: PathBuf,
    extra: std::sync::Arc<std::sync::RwLock<Extra>>,
}

/// The id stored in a folder's project.json (None if it isn't a project).
pub fn project_id_at(dir: &Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Id {
        id: String,
    }
    let b = std::fs::read(dir.join("project.json")).ok()?;
    serde_json::from_slice::<Id>(&b).ok().map(|x| x.id).filter(|id| Store::valid_id(id))
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), extra: Default::default() }
    }

    fn extra(&self) -> std::sync::RwLockReadGuard<'_, Extra> {
        self.extra.read().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn dir(&self, id: &str) -> PathBuf {
        match self.extra().index.get(id) {
            Some(d) => d.clone(),
            None => self.root.join(id),
        }
    }

    /// Other project roots and single project folders to include; returns
    /// the ids skipped because a project with the same id is already known
    /// (the projects folder wins, then roots, then single folders, in order).
    pub fn set_locations(&self, roots: Vec<PathBuf>, projects: Vec<PathBuf>) -> Vec<(String, PathBuf)> {
        let mut index: std::collections::HashMap<String, PathBuf> = std::collections::HashMap::new();
        let mut skipped = Vec::new();
        let in_root = |id: &str| self.root.join(id).join("project.json").is_file();
        let mut add = |id: String, d: PathBuf, index: &mut std::collections::HashMap<String, PathBuf>| {
            if same_dir(&d, &self.root.join(&id)) {
                return;
            }
            if in_root(&id) || index.contains_key(&id) {
                if !index.get(&id).is_some_and(|x| same_dir(x, &d)) {
                    skipped.push((id, d));
                }
                return;
            }
            index.insert(id, d);
        };
        for r in &roots {
            for e in std::fs::read_dir(r).into_iter().flatten().flatten() {
                if let Some(id) = project_id_at(&e.path()) {
                    add(id, e.path(), &mut index);
                }
            }
        }
        for d in &projects {
            if let Some(id) = project_id_at(d) {
                add(id, d.clone(), &mut index);
            }
        }
        let mut x = self.extra.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        *x = Extra { roots, projects, index };
        skipped
    }

    pub fn locations(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let x = self.extra();
        (x.roots.clone(), x.projects.clone())
    }

    /// Is the project outside the projects folder?
    pub fn is_external(&self, id: &str) -> bool {
        self.extra().index.contains_key(id)
    }

    pub fn path(&self, id: &str, rel: &str) -> PathBuf {
        self.dir(id).join(rel)
    }

    /// Project ids come from the client: only plain names (letters, digits,
    /// `-`, `_`, `.` not leading), never paths.
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 160
            && !id.starts_with('.')
            && id.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
            && !id.contains("..")
    }

    pub fn create(&self, id: &str, input: &str) -> Result<Project, StoreError> {
        if !Self::valid_id(id) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        std::fs::create_dir_all(self.dir(id))?;
        let mut p = Project::new(id, input);
        self.save_raw(&p)?;
        p.dir = abs(&self.dir(id));
        Ok(p)
    }

    pub fn exists(&self, id: &str) -> bool {
        Self::valid_id(id) && self.path(id, "project.json").is_file()
    }

    pub fn load(&self, id: &str) -> Result<Project, StoreError> {
        if !Self::valid_id(id) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let path = self.path(id, "project.json");
        let b = std::fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StoreError::NotFound(id.to_string()),
            _ => e.into(),
        })?;
        let v: serde_json::Value = serde_json::from_slice(&b)?;
        if !v.is_object() {
            return Err(std::io::Error::other("project.json is not a JSON object").into());
        }
        let ver = super::migrate::version_of(&v);
        let cur = super::migrate::current();
        if ver > cur {
            // never "migrate" (and so overwrite) what a newer engine wrote (A-2)
            return Err(StoreError::Newer(id.to_string(), ver));
        }
        let mut p: Project = if ver < cur {
            // one migration at a time (concurrent loads of the same project)
            static MIGRATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _g = MIGRATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let raw = std::fs::read(&path)?;
            let mut v: serde_json::Value = serde_json::from_slice(&raw)?;
            let ver = super::migrate::version_of(&v);
            if ver < cur {
                // the original stays next to it, once per old version
                let bak = path.with_file_name(format!("project.json.bak-@{ver}"));
                if !bak.exists() {
                    write_atomic(&bak, &raw)?;
                }
                super::migrate::chain(&mut v, ver, &self.dir(id))?;
                let mut p: Project = serde_json::from_value(v)?;
                p.id = id.to_string();
                tracing::info!("migrated project {id} from @{ver} to {}", super::model::SCHEMA);
                self.save_raw(&p)?;
                p
            } else {
                serde_json::from_value(v)?
            }
        } else {
            serde_json::from_value(v)?
        };
        // the folder names the project: a hand-made copy still carries the
        // original's id, and saving under that would overwrite the original
        p.id = id.to_string();
        drop_unsafe_paths(&mut p);
        drop_bad_values(&mut p);
        if p.uid.is_empty() {
            p.uid = super::model::new_uid();
            self.save_raw(&p)?;
        }
        relink_exports(&mut p, &self.dir(id));
        p.dir = abs(&self.dir(id));
        Ok(p)
    }

    /// Save with `updated_at` bumped; write-then-rename so a crash never leaves
    /// a half-written project.json.
    pub fn save(&self, p: &mut Project) -> Result<(), StoreError> {
        p.updated_at = now();
        p.revision += 1;
        self.save_raw(p)
    }

    fn save_raw(&self, p: &Project) -> Result<(), StoreError> {
        // `dir` is where it was loaded from, not part of the project
        let mut v = serde_json::to_value(p)?;
        if let Some(o) = v.as_object_mut() {
            o.remove("dir");
        }
        write_atomic(&self.path(&p.id, "project.json"), &serde_json::to_vec_pretty(&v)?)?;
        Ok(())
    }

    /// All projects, newest first.
    pub fn list(&self) -> Vec<Project> {
        let external: Vec<String> = self.extra().index.keys().cloned().collect();
        let mut out: Vec<Project> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| self.load(&e.file_name().to_string_lossy()).ok())
            .chain(external.iter().filter_map(|id| self.load(id).ok()))
            .collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }

    /// Project folders that can't be opened: (folder, why) (JA-21).
    pub fn broken(&self) -> Vec<(PathBuf, StoreError)> {
        let (roots, dirs) = self.locations();
        let mut all: Vec<PathBuf> =
            std::iter::once(&self.root).chain(&roots).flat_map(|r| std::fs::read_dir(r).into_iter().flatten().flatten().map(|e| e.path())).collect();
        all.extend(dirs);
        let mut out = Vec::new();
        for d in all.into_iter().filter(|d| d.join("project.json").is_file()) {
            let name = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let id = if same_dir(&d, &self.root.join(&name)) { Some(name) } else { project_id_at(&d) };
            let e = match id {
                // (one hidden by another project with its id isn't broken)
                Some(id) if same_dir(&self.dir(&id), &d) => match self.load(&id) {
                    Ok(_) => continue,
                    Err(e) => e,
                },
                Some(_) => continue,
                None => match std::fs::read(d.join("project.json")) {
                    Err(e) => e.into(),
                    Ok(b) => match serde_json::from_slice::<serde_json::Value>(&b) {
                        Err(e) => e.into(),
                        Ok(_) => std::io::Error::other("project.json has no valid project id").into(),
                    },
                },
            };
            out.push((d, e));
        }
        out
    }

    /// Projects in other places: id → folder.
    pub fn external(&self) -> std::collections::HashMap<String, PathBuf> {
        self.extra().index.clone()
    }

    /// Ids of every known project (projects folder + other locations).
    pub fn ids(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|id| self.exists(id))
            .collect();
        out.extend(self.extra().index.keys().cloned());
        out
    }

    /// Delete a project, except what was exported into its own `exports/`.
    /// `project.json` goes last: if a file is held open, the project stays
    /// listed and can be deleted again.
    pub fn delete(&self, id: &str) -> Result<(), StoreError> {
        if !Self::valid_id(id) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let d = self.dir(id);
        if !d.join("project.json").is_file() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let exports = d.join("exports");
        let keep = std::fs::read_dir(&exports).is_ok_and(|mut e| e.next().is_some());
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            if e.file_name() == "project.json" || (keep && e.path() == exports) {
                continue;
            }
            if e.file_type()?.is_dir() { std::fs::remove_dir_all(e.path())? } else { std::fs::remove_file(e.path())? }
        }
        std::fs::remove_file(d.join("project.json"))?;
        if !keep {
            let _ = std::fs::remove_dir(&d);
        }
        Ok(())
    }
}

/// Is `rel` a path that stays inside the project folder?
pub fn is_inside(rel: &str) -> bool {
    let p = Path::new(rel);
    !rel.is_empty() && p.components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
}

/// A project folder can come from someone else: paths pointing out of it would
/// be read, and deleted by a cleanup.
fn drop_unsafe_paths(p: &mut Project) {
    p.stems.retain(|s| is_inside(&s.dir));
    if p.audio.as_ref().is_some_and(|a| !is_inside(&a.file)) {
        p.audio = None;
    }
}

/// Values no Cliper writes (a file edited by hand): negative margins made a
/// cleanup delete video in use, a huge range ran out of memory (D-10).
fn drop_bad_values(p: &mut Project) {
    // a week; no broadcast is longer
    const MAX: f64 = 7.0 * 86400.0;
    let ok = |a: f64, b: f64| a.is_finite() && b.is_finite() && a >= 0.0 && a < b && b <= MAX;
    let n = (p.songs.len(), p.stems.len());
    p.songs.retain(|s| ok(s.start, s.end));
    p.stems.retain(|s| ok(s.start, s.end) && s.sample_rate > 0);
    if n != (p.songs.len(), p.stems.len()) {
        tracing::warn!("{}: ignored songs or separated ranges with impossible times", p.id);
    }
    for s in p.songs.iter_mut() {
        s.mutes.retain(|m| m.start.is_finite() && m.end.is_finite() && m.start < m.end && m.fade_in >= 0.0 && m.fade_out >= 0.0);
        for f in [&mut s.fade_in, &mut s.fade_out] {
            *f = f.filter(|x| x.is_finite() && *x >= 0.0);
        }
    }
    for l in [&mut p.talk, &mut p.talk_scanned, &mut p.talk_pending] {
        l.retain(|r| ok(r.0, r.1));
    }
    if let Err(e) = crate::engine::validate_settings(&p.settings) {
        tracing::warn!("{}: settings replaced by defaults: {e}", p.id);
        p.settings = super::model::Settings { output_dir: p.settings.output_dir.take(), audio_track: p.settings.audio_track, ..Default::default() };
    }
}

/// Export records are absolute (exports may go to an output folder): one that
/// pointed into the project's own `exports/` before the folder moved (or was
/// copied) is pointed at the same file here (QA-17).
fn abs(d: &Path) -> std::path::PathBuf {
    std::path::absolute(d).unwrap_or_else(|_| d.to_path_buf())
}

fn relink_exports(p: &mut Project, dir: &Path) {
    for s in p.songs.iter_mut() {
        let Some(e) = s.export.as_mut() else { continue };
        let old = Path::new(&e.path);
        if old.is_file() && old.starts_with(dir) {
            continue;
        }
        let in_old_exports = old.parent().and_then(|d| d.file_name()).is_some_and(|n| n == "exports");
        if let Some(name) = old.file_name().filter(|_| in_old_exports) {
            let here = dir.join("exports").join(name);
            if here.is_file() && !old.starts_with(dir) {
                e.path = here.to_string_lossy().into_owned();
            }
        }
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Write `bytes` to a unique temp file next to `path`, flush it to disk, then
/// rename it over `path` (retrying briefly: on Windows an antivirus or indexer
/// can hold the target open for a moment).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    rename_retry(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Rename over `to`, retrying briefly while something else holds it open.
pub fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut delay = 20u64;
    for _ in 0..5 {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                delay *= 2;
            }
            r => return r,
        }
    }
    std::fs::rename(from, to)
}
