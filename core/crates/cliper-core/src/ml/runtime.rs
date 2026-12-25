//! ONNX Runtime setup: CUDA DLL discovery and session creation (CUDA EP → CPU).
//!
//! The CUDA execution provider (`onnxruntime_providers_cuda.dll`, CUDA 13 build)
//! needs cudart/cublas/cufft 13 and cuDNN 9 at load time. Windows resolves those
//! through the DLL search path, so known runtime folders are prepended to `PATH`
//! once, before the first session is created:
//!   1. `$CLIPER_CUDA_DIR`
//!   2. `<exe dir>/cuda`
//!   3. `runtime/cuda` in any ancestor of the exe (dev checkout)
//!   4. `$CUDA_PATH/bin/x64`, `$CUDA_PATH/bin`

use crate::engine::LockExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use ort::ep;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeInfo {
    pub cuda_dirs: Vec<PathBuf>,
}

static INIT: OnceLock<RuntimeInfo> = OnceLock::new();

fn candidate_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(d) = std::env::var_os("CLIPER_CUDA_DIR") {
        out.push(PathBuf::from(d));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            out.push(dir.join("cuda"));
            for anc in dir.ancestors() {
                let p = anc.join("runtime").join("cuda");
                if p.is_dir() {
                    out.push(p);
                    break;
                }
            }
        }
    // the CUDA add-on the app installs on first run
    out.push(crate::addon::cuda_addon_dir());
    if let Some(cp) = std::env::var_os("CUDA_PATH") {
        let cp = PathBuf::from(cp);
        out.push(cp.join("bin").join("x64"));
        out.push(cp.join("bin"));
    }
    out.into_iter().filter(|p| p.is_dir()).collect()
}

/// Register CUDA runtime folders on the DLL search path (idempotent).
pub fn init() -> &'static RuntimeInfo {
    INIT.get_or_init(|| {
        let dirs = candidate_dirs();
        if !dirs.is_empty() {
            let mut paths: Vec<PathBuf> = dirs.clone();
            if let Some(p) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&p));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                // SAFETY: `cliper` calls init() first thing in main, before the
                // tokio runtime or any other thread exists; later calls return
                // the cached result without touching the environment.
                unsafe { std::env::set_var("PATH", joined) };
            }
        }
        RuntimeInfo { cuda_dirs: dirs }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Cuda,
    Cpu,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("model file not found: {0}")]
    Missing(PathBuf),
    #[error("onnxruntime: {0}")]
    Ort(String),
}

impl<T> From<ort::Error<T>> for ModelError {
    fn from(e: ort::Error<T>) -> Self {
        ModelError::Ort(e.to_string())
    }
}

/// Outcome of the most recent attempt to start the CUDA execution provider
/// (None until a session has been opened with CUDA allowed).
#[derive(Debug, Clone, Serialize)]
pub struct CudaStatus {
    pub ok: bool,
    pub reason: Option<String>,
}

static CUDA_STATUS: Mutex<Option<CudaStatus>> = Mutex::new(None);

/// When CUDA last failed to start, if it had worked before in this process.
static CUDA_LOST: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// A GPU that worked and then failed (driver restart, waking from sleep) is
/// worth another try after a while; without this a session opened on the CPU
/// meanwhile would stay there until the engine restarts (C-8).
pub fn gpu_worth_retrying() -> bool {
    CUDA_LOST.lk().is_some_and(|t| t.elapsed() > std::time::Duration::from_secs(120))
}

pub fn cuda_status() -> Option<CudaStatus> {
    CUDA_STATUS.lk().clone()
}

/// GPU name and memory from `nvidia-smi` (first GPU), if available.
pub fn gpu_name() -> Option<(String, u64)> {
    let mut c = std::process::Command::new("nvidia-smi");
    c.args(["--query-gpu=name,memory.total", "--format=csv,noheader,nounits"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let out = c.output().ok().filter(|o| o.status.success())?;
    let line = String::from_utf8_lossy(&out.stdout).lines().next()?.to_string();
    let (name, mem) = line.rsplit_once(',')?;
    Some((name.trim().to_string(), mem.trim().parse().unwrap_or(0)))
}

/// Open `model`, preferring CUDA unless `prefer_cpu`. Returns the device used.
pub fn open_session(model: &Path, prefer_cpu: bool) -> Result<(Session, Device), ModelError> {
    if !model.is_file() {
        return Err(ModelError::Missing(model.to_path_buf()));
    }
    init();
    let build = |cuda: bool| -> Result<Session, ModelError> {
        let mut b = Session::builder()?.with_optimization_level(GraphOptimizationLevel::Level3)?;
        if cuda {
            // grow the memory arena only as needed (the default doubles), so
            // smaller GPUs fit the separator next to the tagger
            let cuda = ep::CUDA::default().with_arena_extend_strategy(ep::ArenaExtendStrategy::SameAsRequested);
            b = b.with_execution_providers([cuda.build().error_on_failure()])?;
        }
        Ok(b.commit_from_file(model)?)
    };
    if !prefer_cpu {
        match build(true) {
            Ok(s) => {
                *CUDA_STATUS.lk() = Some(CudaStatus { ok: true, reason: None });
                *CUDA_LOST.lk() = None;
                return Ok((s, Device::Cuda));
            }
            Err(e) => {
                tracing::warn!("CUDA execution provider unavailable, falling back to CPU: {e}");
                let mut lost = CUDA_LOST.lk();
                let worked = CUDA_STATUS.lk().replace(CudaStatus { ok: false, reason: Some(e.to_string()) }).is_some_and(|s| s.ok);
                if worked || lost.is_some() {
                    *lost = Some(std::time::Instant::now());
                }
            }
        }
    }
    let s = build(false)?;
    Ok((s, Device::Cpu))
}
