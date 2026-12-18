//! Subtitle sync (docs/subtitle-sync.md): gives every line of a subtitle file the
//! moment its words are spoken in the film, with speech recognition on the
//! graphics card. An optional download, made only when the user asks for it
//! in Settings, and removable there:
//!
//! ```text
//! subsync/
//!   uv/uv.exe          Astral's uv, which installs the rest (checksum checked)
//!   python/            a private Python 3.14: not registered with Windows, not on the PATH
//!   env/               its packages: PyTorch with CUDA, transformers, sentence-transformers, Silero VAD
//!   models/            Cohere Transcribe 2 Nano, BGE-M3 (half size), at pinned revisions
//!   siphon_sync.py     the sync itself (src-tauri/sync), written out from the app
//!   work/              synced copies, kept only while a choice of tracks or an unfinished copy uses them
//!   ready.json         written last: the install is whole
//! ```

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::binaries::sources::find_sha256;
use crate::binaries::BinaryManager;
use crate::error::{AppError, ErrorKind, Result};
use crate::process;

/// Carries a [`SubSyncStatus`] whenever the download's state or progress changes.
pub const STATUS_EVENT: &str = "subsync://status";
/// Carries a [`SyncProgress`] while a file is synced.
pub const PROGRESS_EVENT: &str = "subsync://progress";

const SCRIPT: &str = include_str!("../../sync/siphon_sync.py");
/// Every package but PyTorch, at the versions tested (`uv pip freeze`, 2026-12-18).
const REQUIREMENTS: &str = include_str!("../../sync/requirements.txt");
const UV_VERSION: &str = "0.13.10";
const UV_ASSET: &str = "uv-x86_64-pc-windows-msvc.zip";
const PYTHON: &str = "3.14";
const TORCH: [&str; 2] = ["torch==2.11.0+cu128", "torchaudio==2.11.0+cu128"];
const TORCH_INDEX: &str = "https://download.pytorch.org/whl/cu128";
/// Raised when the packages or models change: an older install is made again,
/// at launch (`is_outdated`). 2: Cohere Transcribe 2 Nano in place of Qwen3-ASR
/// and Qwen3-ForcedAligner (2026-12-18).
const VERSION: u32 = 2;
/// What is downloaded, measured 2026-12-18: the packages (PyTorch alone is 2.8 GB) and the models.
const LIBRARIES_BYTES: u64 = 2_900_000_000;
const MODELS_BYTES: u64 = 3_208_933_403;
/// What it takes on disk once installed: the packages 4.8 GB, the models 2.1 GB.
const DISK_BYTES: u64 = 7_000_000_000;
/// The models and their work need this much of the graphics card's memory.
const MIN_VRAM_MB: u64 = 6000;
/// What one sync takes of the graphics card's memory at its peak: measured
/// 2026-12-18 on Arrival (2 h), 4.2 GiB held by PyTorch (the same over a season's
/// episodes, the models kept loaded), and about half a gigabyte CUDA takes for
/// itself. Syncs take turns, and each waits until this much is free (`wait_for_card`).
const SYNC_VRAM_MB: u64 = 5000;
/// What Windows and the programs on screen keep of a card at the least, which a
/// sync can never have: on a card of under 10 GB, a sync waits only for the rest.
const DESKTOP_VRAM_MB: u64 = 1024;
/// How long the sync's script stays running, its models loaded, after a sync,
/// for the next one: a season's episodes follow each other within moments.
/// Loading the models again took about a third of an episode's sync.
const KEEP_LOADED: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// No NVIDIA graphics card with memory enough: the download isn't offered.
    NoGpu,
    Absent,
    Installing,
    Ready,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Tools,
    Python,
    Libraries,
    Models,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubSyncStatus {
    pub state: State,
    pub step: Option<Step>,
    /// 0–1 over the whole download, while installing.
    pub progress: Option<f64>,
    pub error: Option<String>,
    /// "NVIDIA GeForce RTX 5080 (16 GB)", or why none can be used.
    pub gpu: Option<String>,
    pub download_bytes: u64,
    pub disk_bytes: u64,
}

/// How far a sync has got: which file, at what stage, how far through it.
#[derive(Debug, Clone, Serialize)]
pub struct SyncProgress {
    pub key: String,
    pub stage: String,
    pub fraction: f64,
}

/// What a sync found, as the script reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSummary {
    /// Lines in the file.
    pub lines: usize,
    /// Lines given the time of their own words.
    pub by_words: usize,
    /// Lines no speech could be found for, placed by the lines around them.
    pub placed: usize,
    /// Where the first of those now start, in seconds.
    #[serde(default)]
    pub placed_at: Vec<f64>,
    /// In ASS: signs, songs and drawings, moved with the lines spoken around them.
    #[serde(default)]
    pub moved: usize,
    pub seconds: f64,
}

/// The subtitles a sync gives new times to.
pub enum Subtitles<'a> {
    /// A subtitle file, read in `charset` when it isn't UTF-8.
    File { path: &'a Path, charset: Option<&'a str> },
    /// A text subtitle track of the film itself, by its place among its streams.
    Track(usize),
}

pub struct SubSync {
    app: AppHandle,
    root: PathBuf,
    http: reqwest::Client,
    status: Mutex<SubSyncStatus>,
    /// The graphics card, looked for once: (name, memory in MB), or None.
    gpu: tokio::sync::OnceCell<Option<(String, u64)>>,
    installing: tokio::sync::Mutex<()>,
    /// One sync at a time: the models fill most of the graphics card.
    syncing: tokio::sync::Mutex<()>,
    /// The folder the sync running now works in.
    syncing_in: Mutex<Option<PathBuf>>,
    running: AtomicU32,
    cancelled: AtomicBool,
    /// The script, kept running between syncs that follow each other.
    worker: Arc<tokio::sync::Mutex<Option<Worker>>>,
    /// Counts the syncs asked for: the script is ended only if none came since.
    turn: Arc<AtomicU64>,
}

/// The sync's script running as `serve`, which syncs one file after another
/// as they are written to it, its models loaded once.
struct Worker {
    child: tokio::process::Child,
    pid: u32,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    /// The last of what it printed on stderr, for when it dies.
    errors: Arc<Mutex<std::collections::VecDeque<String>>>,
}

impl Worker {
    fn errors(&self) -> String {
        Vec::from(self.errors.lock().unwrap().clone()).join("\n")
    }

    /// Closes its input, which ends it once it has finished, and kills it if it doesn't end.
    async fn end(self) {
        let Self {
            mut child, pid, stdin, ..
        } = self;
        drop(stdin);
        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            process::kill_tree(pid).await;
        }
    }
}

impl SubSync {
    pub fn new(app: &AppHandle) -> Result<Self> {
        let root = app
            .path()
            .app_local_data_dir()
            .map_err(|err| AppError::setup("Couldn't locate the app data folder.").with_details(err.to_string()))?
            .join("subsync");
        let http = crate::throttle::follow_system_proxy(reqwest::Client::builder())
            .user_agent(concat!("Siphon/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        let sync = Self {
            app: app.clone(),
            status: Mutex::new(SubSyncStatus {
                state: State::Absent,
                step: None,
                progress: None,
                error: None,
                gpu: None,
                download_bytes: LIBRARIES_BYTES + MODELS_BYTES,
                disk_bytes: DISK_BYTES,
            }),
            root,
            http,
            gpu: tokio::sync::OnceCell::new(),
            installing: tokio::sync::Mutex::new(()),
            syncing: tokio::sync::Mutex::new(()),
            syncing_in: Mutex::new(None),
            running: AtomicU32::new(0),
            cancelled: AtomicBool::new(false),
            worker: Arc::new(tokio::sync::Mutex::new(None)),
            turn: Arc::new(AtomicU64::new(0)),
        };
        if sync.is_installed() {
            sync.status.lock().unwrap().state = State::Ready;
        }
        Ok(sync)
    }

    fn python(&self) -> PathBuf {
        self.root.join("env").join("Scripts").join("python.exe")
    }

    fn models(&self) -> PathBuf {
        self.root.join("models")
    }

    /// The version of the install that was finished here, if one was.
    fn installed_version(&self) -> Option<u32> {
        #[derive(Deserialize)]
        struct Ready {
            version: u32,
        }
        let bytes = std::fs::read(self.root.join("ready.json")).ok()?;
        serde_json::from_slice::<Ready>(&bytes).ok().map(|ready| ready.version)
    }

    fn is_installed(&self) -> bool {
        self.installed_version() == Some(VERSION)
            && self.python().is_file()
            && self.models().join("ready.json").is_file()
    }

    /// Whether an older Siphon finished an install here, of other packages or
    /// models: it is made again at launch, as the tools update themselves, since
    /// the user asked for subtitle sync once already. Only what changed is
    /// downloaded, and what is no longer used is deleted.
    pub fn is_outdated(&self) -> bool {
        self.installed_version().is_some_and(|version| version != VERSION)
    }

    /// The current state, with the graphics card looked for the first time.
    pub async fn status(&self) -> SubSyncStatus {
        let gpu = self.gpu().await;
        let mut status = self.status.lock().unwrap();
        status.gpu = Some(match &gpu {
            Some((name, mb)) => format!("{name} ({} GB)", (mb + 512) / 1024),
            None => "No NVIDIA graphics card was found.".to_string(),
        });
        let usable = gpu.as_ref().is_some_and(|(_, mb)| *mb >= MIN_VRAM_MB);
        if !usable && status.state == State::Absent {
            status.state = State::NoGpu;
            if let Some((name, mb)) = &gpu {
                status.gpu = Some(format!(
                    "{name} has {} GB of memory; subtitle sync needs 6 GB.",
                    (mb + 512) / 1024
                ));
            }
        }
        status.clone()
    }

    /// How much of the graphics card's memory is free now, and how much it has, in MB.
    async fn card_memory(&self) -> Option<(u64, u64)> {
        let mut cmd = process::command("nvidia-smi");
        cmd.args(["--query-gpu=memory.free,memory.total", "--format=csv,noheader,nounits"]);
        let output = process::output_within(cmd, Duration::from_secs(10))
            .await
            .ok()
            .flatten()?;
        parse_memory(&String::from_utf8_lossy(&output.stdout))
    }

    /// Waits until the graphics card has the memory a sync takes free: a game or
    /// another program may be using it, and a sync sharing the card with it would
    /// crawl (on memory the driver lends from the PC) or fail. Says so meanwhile, as
    /// stage `card` of `key`'s progress (how much of what it needs is free), and
    /// stops waiting when the sync is stopped. A card that can't be asked is taken
    /// as free: nothing is gained by refusing.
    async fn wait_for_card(&self, key: &str) -> Result<()> {
        let mut said = false;
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(AppError::cancelled());
            }
            let Some((free, total)) = self.card_memory().await else {
                return Ok(());
            };
            let need = vram_needed(total);
            if free >= need {
                if said {
                    crate::log::line(
                        &self.app,
                        &format!("subtitle sync: the graphics card has {free} MB free, going on"),
                    );
                }
                return Ok(());
            }
            if !said {
                said = true;
                crate::log::line(
                    &self.app,
                    &format!(
                        "subtitle sync: waiting for the graphics card, {free} MB free of {total} MB, needs {need} MB"
                    ),
                );
            }
            let _ = self.app.emit(
                PROGRESS_EVENT,
                SyncProgress {
                    key: key.to_string(),
                    stage: "card".into(),
                    fraction: free as f64 / need as f64,
                },
            );
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if self.cancelled.load(Ordering::SeqCst) {
                    return Err(AppError::cancelled());
                }
            }
        }
    }

    async fn gpu(&self) -> Option<(String, u64)> {
        self.gpu
            .get_or_init(|| async {
                let mut cmd = process::command("nvidia-smi");
                cmd.args(["--query-gpu=name,memory.total", "--format=csv,noheader,nounits"]);
                let output = process::output_within(cmd, Duration::from_secs(10))
                    .await
                    .ok()
                    .flatten()?;
                parse_gpu(&String::from_utf8_lossy(&output.stdout))
            })
            .await
            .clone()
    }

    fn update(&self, change: impl FnOnce(&mut SubSyncStatus)) {
        let status = {
            let mut status = self.status.lock().unwrap();
            change(&mut status);
            status.clone()
        };
        let _ = self.app.emit(STATUS_EVENT, status);
    }

    fn at(&self, step: Step, progress: f64) {
        self.update(|status| {
            status.state = State::Installing;
            status.step = Some(step);
            status.progress = Some(progress.clamp(0.0, 1.0));
            status.error = None;
        });
    }

    // ── The download ────────────────────────────────────────────────────

    /// Downloads and installs everything, carrying on from what an earlier
    /// attempt finished. Progress comes as [`STATUS_EVENT`]s.
    pub async fn install(&self) -> Result<()> {
        let Ok(_installing) = self.installing.try_lock() else {
            return Ok(());
        };
        let status = self.status().await;
        if status.state == State::NoGpu {
            return Err(AppError::setup(status.gpu.unwrap_or_default()));
        }
        let result = self.install_steps().await;
        match &result {
            Ok(()) => self.update(|status| {
                status.state = State::Ready;
                status.step = None;
                status.progress = None;
                status.error = None;
            }),
            Err(error) => {
                crate::log::line(
                    &self.app,
                    &format!("subtitle sync install failed: {} {:?}", error.message, error.details),
                );
                self.update(|status| {
                    status.state = State::Failed;
                    status.progress = None;
                    status.error = Some(error.message.clone());
                });
            }
        }
        result
    }

    async fn install_steps(&self) -> Result<()> {
        let total = (LIBRARIES_BYTES + MODELS_BYTES) as f64;
        let share_libraries = LIBRARIES_BYTES as f64 / total;
        tokio::fs::create_dir_all(&self.root).await?;
        let _ = tokio::fs::remove_file(self.root.join("ready.json")).await;

        self.at(Step::Tools, 0.0);
        let uv = self.root.join("uv").join("uv.exe");
        if !uv.is_file() {
            self.fetch_uv(&uv).await?;
        }

        self.at(Step::Python, 0.005);
        if !self.python().is_file() {
            self.uv(
                &uv,
                &["python", "install", PYTHON, "--no-bin", "--no-registry"],
                "Python couldn't be installed.",
            )
            .await?;
            let env = self.root.join("env");
            let env = env.to_string_lossy();
            self.uv(&uv, &["venv", &env, "--python", PYTHON], "Python couldn't be set up.")
                .await?;
        }

        self.at(Step::Libraries, 0.01);
        let cache = self.root.join("cache");
        let watching = self.watch_folder(cache.clone(), LIBRARIES_BYTES, |done| {
            self.at(Step::Libraries, 0.01 + done * (share_libraries - 0.01));
        });
        let python = self.python();
        let python = python.to_string_lossy();
        let mut torch = vec!["pip", "install", "--python", &python, "--index-url", TORCH_INDEX];
        torch.extend(TORCH);
        let requirements = self.root.join("requirements.txt");
        tokio::fs::write(&requirements, REQUIREMENTS).await?;
        let requirements = requirements.to_string_lossy();
        let libraries = async {
            self.uv(&uv, &torch, "PyTorch couldn't be installed.").await?;
            self.uv(
                &uv,
                &["pip", "install", "--python", &python, "--no-deps", "-r", &requirements],
                "The AI libraries couldn't be installed.",
            )
            .await
        };
        let installed = tokio::select! {
            result = libraries => result,
            () = watching => unreachable!("the watch runs until stopped"),
        };
        installed?;
        // What an older install has that these don't use goes: Qwen3-ASR and the packages only it needed.
        let freeze = self
            .uv(
                &uv,
                &["pip", "freeze", "--python", &python],
                "The AI libraries couldn't be listed.",
            )
            .await?;
        let unused = unlisted(&freeze);
        if !unused.is_empty() {
            let mut uninstall = vec!["pip", "uninstall", "--python", &python];
            uninstall.extend(unused.iter().map(String::as_str));
            self.uv(&uv, &uninstall, "Libraries no longer used couldn't be removed.")
                .await?;
        }
        // The packages are copied out of uv's cache (UV_LINK_MODE=copy), so it can go.
        let _ = tokio::fs::remove_dir_all(&cache).await;

        self.at(Step::Models, share_libraries);
        self.write_script().await?;
        let script = self.root.join("siphon_sync.py");
        let models = self.models();
        let mut cmd = self.python_command();
        cmd.arg(&script).arg("setup").arg("--models").arg(&models);
        let outcome = self
            .run_script(cmd, |line| {
                if line.get("stage").and_then(|v| v.as_str()) == Some("models") {
                    let done = line.get("done").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
                    let all = line
                        .get("total")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(1.0)
                        .max(1.0);
                    self.at(Step::Models, share_libraries + (done / all) * (1.0 - share_libraries));
                }
            })
            .await
            .map_err(|err| AppError::setup("The models couldn't be downloaded.").with_details(err))?;
        if let Err(message) = outcome {
            return Err(AppError::setup("The models couldn't be downloaded.").with_details(message));
        }
        // The downloader's logs.
        let _ = tokio::fs::remove_dir_all(self.root.join("hf")).await;
        tokio::fs::write(self.root.join("ready.json"), format!("{{\"version\": {VERSION}}}")).await?;
        Ok(())
    }

    /// uv, from its GitHub release, checked against its published checksum.
    async fn fetch_uv(&self, dest: &Path) -> Result<()> {
        let base = format!("https://github.com/astral-sh/uv/releases/download/{UV_VERSION}/{UV_ASSET}");
        let checksum = self
            .http
            .get(format!("{base}.sha256"))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let expected = find_sha256(&checksum, UV_ASSET)
            .ok_or_else(|| AppError::setup("uv has no published checksum, so it wasn't installed."))?;
        let response = self.http.get(&base).send().await?.error_for_status()?;
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        let mut hasher = Sha256::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            bytes.extend_from_slice(&chunk);
        }
        if hex::encode(hasher.finalize()) != expected {
            return Err(AppError::setup(
                "The uv download didn't match its published checksum, so it wasn't installed.",
            ));
        }
        let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
        let dest = dest.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<()> {
            std::fs::create_dir_all(&dir)?;
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))
                .map_err(|err| AppError::setup("Couldn't unpack uv.").with_details(err.to_string()))?;
            let mut entry = zip
                .by_name("uv.exe")
                .map_err(|err| AppError::setup("The uv download didn't hold uv.exe.").with_details(err.to_string()))?;
            let mut out = std::fs::File::create(&dest)?;
            std::io::copy(&mut entry, &mut out)?;
            Ok(())
        })
        .await
        .map_err(|err| AppError::internal("Unpacking uv was interrupted.").with_details(err.to_string()))?
    }

    /// Runs uv with everything it makes kept inside Siphon's folder, and returns what it printed.
    async fn uv(&self, uv: &Path, args: &[&str], failed: &str) -> Result<String> {
        let mut cmd = process::command(uv);
        cmd.args(args)
            .current_dir(&self.root)
            .env("UV_PYTHON_INSTALL_DIR", self.root.join("python"))
            .env("UV_CACHE_DIR", self.root.join("cache"))
            .env("UV_LINK_MODE", "copy")
            // Only the Python installed here, never one on the PC.
            .env("UV_PYTHON_PREFERENCE", "only-managed")
            .env("UV_NO_CONFIG", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = cmd.output().await?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let details = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = details.lines().rev().take(20).collect();
        Err(AppError::setup(failed).with_details(tail.into_iter().rev().collect::<Vec<_>>().join("\n")))
    }

    /// Reports how full `folder` is against `expected` bytes, twice a second, until dropped.
    async fn watch_folder(&self, folder: PathBuf, expected: u64, report: impl Fn(f64) + Send) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let folder = folder.clone();
            let size = tokio::task::spawn_blocking(move || folder_size(&folder))
                .await
                .unwrap_or(0);
            report((size as f64 / expected as f64).min(0.99));
        }
    }

    async fn write_script(&self) -> Result<()> {
        let path = self.root.join("siphon_sync.py");
        if tokio::fs::read_to_string(&path).await.ok().as_deref() != Some(SCRIPT) {
            tokio::fs::write(&path, SCRIPT).await?;
        }
        Ok(())
    }

    fn python_command(&self) -> tokio::process::Command {
        let mut cmd = process::command(self.python());
        let bins = self.app.state::<Arc<BinaryManager>>();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bins.ffmpeg_dir()];
        paths.extend(std::env::split_paths(&path));
        cmd.current_dir(&self.root)
            .env("PATH", std::env::join_paths(paths).unwrap_or(path))
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONNOUSERSITE", "1")
            .env("HF_HOME", self.root.join("hf"))
            .env("HF_HUB_DISABLE_TELEMETRY", "1")
            .env("HF_HUB_DISABLE_SYMLINKS_WARNING", "1")
            .env("TRANSFORMERS_VERBOSITY", "error")
            .env("TOKENIZERS_PARALLELISM", "false")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Runs the script, handing each JSON line to `on_line`, until it ends.
    async fn run_script(&self, mut cmd: tokio::process::Command, on_line: impl Fn(&serde_json::Value)) -> Outcome {
        process::below_others(&mut cmd);
        let mut child = cmd.spawn().map_err(|err| err.to_string())?;
        process::end_with_siphon(&child);
        self.running.store(child.id().unwrap_or(0), Ordering::SeqCst);
        let stdout = child.stdout.take().ok_or("no output")?;
        let stderr = child.stderr.take().ok_or("no output")?;
        let errors = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let tail = keep_tail(stderr, errors.clone());
        let mut lines = BufReader::new(stdout).lines();
        let ending = read_events(&mut lines, on_line).await;
        while let Ok(Some(_)) = lines.next_line().await {}
        let status = child.wait().await.map_err(|err| err.to_string())?;
        self.running.store(0, Ordering::SeqCst);
        let _ = tail.await;
        match ending {
            Some(ending) => Ok(ending),
            None => Err(format!(
                "{status}\n{}",
                Vec::from(errors.lock().unwrap().clone()).join("\n")
            )),
        }
    }

    /// Starts the script as `serve`, to sync one file after another with its models loaded once.
    fn start_worker(&self) -> std::io::Result<Worker> {
        let mut cmd = self.python_command();
        cmd.env("HF_HUB_OFFLINE", "1")
            .arg(self.root.join("siphon_sync.py"))
            .arg("serve")
            .arg("--models")
            .arg(self.models())
            .stdin(Stdio::piped());
        process::below_others(&mut cmd);
        let mut child = cmd.spawn()?;
        process::end_with_siphon(&child);
        let pid = child.id().unwrap_or(0);
        let missing = || std::io::Error::other("the sync's script has no input or output");
        let stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let errors = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        keep_tail(stderr, errors.clone());
        Ok(Worker {
            child,
            pid,
            stdin,
            lines: BufReader::new(stdout).lines(),
            errors,
        })
    }

    /// Syncs `job` in the script kept running, starting it if none is. The script
    /// is ended after a failure; after a sync, [`KEEP_LOADED`] later unless another
    /// has begun meanwhile.
    async fn run_job(&self, key: &str, job: &serde_json::Value) -> Result<Outcome> {
        let mut slot = self.worker.lock().await;
        if slot
            .as_mut()
            .is_some_and(|worker| !matches!(worker.child.try_wait(), Ok(None)))
        {
            *slot = None;
        }
        if slot.is_none() {
            // Only once the card has room (a film's own track was taken out first, which needs none);
            // a script kept running holds its share of the card already. Stopped meanwhile, `sync` takes
            // the work folder away, the track taken out with it.
            self.wait_for_card(key).await?;
            let worker = self
                .start_worker()
                .map_err(|err| AppError::internal("The sync couldn't start.").with_details(err.to_string()))?;
            *slot = Some(worker);
        }
        let Some(worker) = slot.as_mut() else {
            unreachable!("started above")
        };
        self.running.store(worker.pid, Ordering::SeqCst);
        let mut line = job.to_string();
        line.push('\n');
        let sent = async {
            worker.stdin.write_all(line.as_bytes()).await?;
            worker.stdin.flush().await
        }
        .await;
        let app = self.app.clone();
        let ending = match sent {
            Ok(()) => {
                read_events(&mut worker.lines, |line| {
                    let progress = SyncProgress {
                        key: key.to_string(),
                        stage: line.get("stage").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        fraction: line.get("fraction").and_then(serde_json::Value::as_f64).unwrap_or(0.0),
                    };
                    let _ = app.emit(PROGRESS_EVENT, progress);
                })
                .await
            }
            Err(_) => None,
        };
        self.running.store(0, Ordering::SeqCst);
        if let Some(Ok(done)) = ending {
            drop(slot);
            self.end_later();
            return Ok(Ok(Ok(done)));
        }
        let Some(worker) = slot.take() else {
            unreachable!("running above")
        };
        let errors = worker.errors();
        worker.end().await;
        Ok(match ending {
            Some(failed) => Ok(failed),
            None => Err(format!("the sync's script ended\n{errors}")),
        })
    }

    /// Ends the script kept running once [`KEEP_LOADED`] has passed with no sync
    /// begun since, giving the graphics card back.
    fn end_later(&self) {
        let (worker, turn) = (self.worker.clone(), self.turn.clone());
        let mine = turn.load(Ordering::SeqCst);
        tokio::spawn(async move {
            tokio::time::sleep(KEEP_LOADED).await;
            let mut slot = worker.lock().await;
            if turn.load(Ordering::SeqCst) == mine {
                if let Some(worker) = slot.take() {
                    worker.end().await;
                }
            }
        });
    }

    /// Takes the download away again, all of it.
    pub async fn remove(&self) -> Result<()> {
        let Ok(_installing) = self.installing.try_lock() else {
            return Err(AppError::new(ErrorKind::Busy, "Subtitle sync is being downloaded."));
        };
        let Ok(_syncing) = self.syncing.try_lock() else {
            return Err(AppError::new(ErrorKind::Busy, "A subtitle file is being synced."));
        };
        if let Some(worker) = self.worker.lock().await.take() {
            worker.end().await;
        }
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::remove_dir_all(&root).or_else(|err| match err.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(err),
            })
        })
        .await
        .map_err(|err| AppError::internal("Removing was interrupted.").with_details(err.to_string()))??;
        self.update(|status| {
            status.state = State::Absent;
            status.step = None;
            status.progress = None;
            status.error = None;
        });
        Ok(())
    }

    // ── A sync ──────────────────────────────────────────────────────────

    /// Syncs `subs` to the speech in stream `stream` of `video`, and returns
    /// the synced copy's path and what was found. `key` names the sync in the
    /// progress events.
    pub async fn sync(
        &self,
        key: &str,
        video: &Path,
        stream: usize,
        language: Option<&str>,
        subs: Subtitles<'_>,
    ) -> Result<(PathBuf, SyncSummary)> {
        if !self.is_installed() {
            return Err(AppError::setup("Subtitle sync isn't downloaded. It's in Settings."));
        }
        let Ok(_syncing) = self.syncing.try_lock() else {
            return Err(AppError::new(
                ErrorKind::Busy,
                "Another subtitle file is being synced. Try again when it's done.",
            ));
        };
        // The script kept running from the last sync stays for this one.
        self.turn.fetch_add(1, Ordering::SeqCst);
        // FFmpeg reads the film all through the sync: it isn't swapped for a new version meanwhile.
        let bins = self.app.state::<Arc<BinaryManager>>().inner().clone();
        let _tools = bins.in_use().await;
        self.cancelled.store(false, Ordering::SeqCst);
        self.write_script().await?;
        let work = self.root.join("work").join(work_id());
        tokio::fs::create_dir_all(&work).await?;
        *self.syncing_in.lock().unwrap() = Some(work.clone());
        let made = self.sync_in(&work, key, &bins, video, stream, language, subs).await;
        *self.syncing_in.lock().unwrap() = None;
        if made.is_err() {
            let _ = tokio::fs::remove_dir_all(&work).await;
        }
        made
    }

    /// The sync itself, in a folder of its own, `work`, which holds only the
    /// synced copy once it has finished; [`Self::sync`] takes the folder away
    /// if it fails.
    #[allow(clippy::too_many_arguments)]
    async fn sync_in(
        &self,
        work: &Path,
        key: &str,
        bins: &BinaryManager,
        video: &Path,
        stream: usize,
        language: Option<&str>,
        subs: Subtitles<'_>,
    ) -> Result<(PathBuf, SyncSummary)> {
        // A track of the film's own is taken out to a file, needed only while the sync reads it.
        // ASS and SSA stay so (their styles, signs and songs are kept); anything else is SRT.
        let (subs, taken_out, charset, stem, kind) = match subs {
            Subtitles::File { path, charset } => {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "subtitles".into());
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                let kind = if ext == "ass" || ext == "ssa" {
                    ext
                } else {
                    "srt".into()
                };
                (path.to_path_buf(), false, charset, stem, kind)
            }
            Subtitles::Track(index) => {
                let film = video
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "film".into());
                let stem = format!("{film} (track {index})");
                let _ = self.app.emit(
                    PROGRESS_EVENT,
                    SyncProgress {
                        key: key.to_string(),
                        stage: "subtitles".into(),
                        fraction: 0.0,
                    },
                );
                let kind = if self.styled(&bins.ffprobe(), video, index).await {
                    "ass"
                } else {
                    "srt"
                };
                let path = work.join(format!("{stem}.{kind}"));
                self.take_out(&bins.ffmpeg(), video, index, kind, &path).await?;
                (path, true, None, stem, kind.to_string())
            }
        };
        let out = work.join(format!("{stem}.synced.{kind}"));

        let job = serde_json::json!({
            "video": video.to_string_lossy(),
            "stream": stream.to_string(),
            "language": language,
            "subs": subs.to_string_lossy(),
            "charset": charset,
            "out": out.to_string_lossy(),
        });
        let outcome = self.run_job(key, &job).await;
        if taken_out {
            let _ = tokio::fs::remove_file(&subs).await;
        }
        let outcome = outcome?;
        if self.cancelled.swap(false, Ordering::SeqCst) {
            return Err(AppError::cancelled());
        }
        let done = match outcome {
            Ok(Ok(done)) => done,
            Ok(Err(message)) => return Err(AppError::new(ErrorKind::Internal, message)),
            Err(details) => {
                crate::log::line(&self.app, &format!("subtitle sync failed: {details}"));
                return Err(AppError::internal("The sync stopped unexpectedly.").with_details(details));
            }
        };
        let summary: SyncSummary = serde_json::from_value(done)
            .map_err(|err| AppError::internal("The sync's report couldn't be read.").with_details(err.to_string()))?;
        crate::log::line(
            &self.app,
            &format!(
                "subtitle sync: {} of {} lines by their words, {} placed by their neighbours, {:.0} s",
                summary.by_words, summary.lines, summary.placed, summary.seconds
            ),
        );
        Ok((out, summary))
    }

    /// Takes away every synced copy but those at `keep`, and the folder of a
    /// sync running now: a synced copy is kept only while a choice of tracks
    /// or an unfinished copy uses it (`src/stores/subsync.ts` says which).
    pub async fn keep_only(&self, keep: &[PathBuf]) {
        let Ok(mut folders) = tokio::fs::read_dir(self.root.join("work")).await else {
            return;
        };
        let running = self.syncing_in.lock().unwrap().clone();
        while let Ok(Some(entry)) = folders.next_entry().await {
            let path = entry.path();
            let used = keep.iter().any(|kept| kept.parent() == Some(path.as_path()));
            if used || running.as_ref() == Some(&path) {
                continue;
            }
            if path.is_dir() {
                let _ = tokio::fs::remove_dir_all(&path).await;
            } else {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }

    /// Takes away every synced copy but those at `keep`, as Siphon closes and
    /// again at launch, in case the last session never closed. A film's
    /// choices of tracks aren't kept across a restart, so only a paused or
    /// failed copy of its tracks may still read one: those are kept
    /// (`DownloadManager::inputs_kept`), for Resume and Try again.
    pub fn keep_work(&self, keep: &[PathBuf]) {
        let Ok(entries) = std::fs::read_dir(self.root.join("work")) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if keep.iter().any(|kept| kept.parent() == Some(path.as_path())) {
                continue;
            }
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }

    /// Whether subtitle track `index` of `video` is ASS or SSA, which a sync keeps as it is.
    async fn styled(&self, ffprobe: &Path, video: &Path, index: usize) -> bool {
        let mut cmd = process::command(ffprobe);
        cmd.args(["-v", "error", "-select_streams", &index.to_string()])
            .args(["-show_entries", "stream=codec_name", "-of", "csv=p=0"])
            .arg(video);
        cmd.output()
            .await
            .is_ok_and(|out| matches!(String::from_utf8_lossy(&out.stdout).trim(), "ass" | "ssa"))
    }

    /// Writes text subtitle track `index` of `video` out to a file, for a sync
    /// of subtitles the film already has: as ASS when it is (`kind`), copied as
    /// it is, else as SRT. FFmpeg reads the whole film for it (a track's packets
    /// are spread all through it): seconds on an SSD.
    async fn take_out(&self, ffmpeg: &Path, video: &Path, index: usize, kind: &str, file: &Path) -> Result<()> {
        let codec = if kind == "ass" { "copy" } else { "srt" };
        let mut cmd = process::command(ffmpeg);
        cmd.args(["-v", "error", "-nostdin", "-y", "-i"])
            .arg(video)
            .args(["-map", &format!("0:{index}"), "-c:s", codec, "-f", kind])
            .arg(file)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        process::below_others(&mut cmd);
        let child = cmd.spawn()?;
        process::end_with_siphon(&child);
        self.running.store(child.id().unwrap_or(0), Ordering::SeqCst);
        let output = child.wait_with_output().await;
        self.running.store(0, Ordering::SeqCst);
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(AppError::cancelled());
        }
        let output = output?;
        if !output.status.success() {
            let details = String::from_utf8_lossy(&output.stderr).trim().to_string();
            crate::log::line(
                &self.app,
                &format!("subtitle sync: taking out track {index} failed: {details}"),
            );
            return Err(AppError::internal("Couldn't take the subtitles out of the film.").with_details(details));
        }
        Ok(())
    }

    /// Stops the sync running now, if any: what it runs, or its wait for the graphics card.
    pub async fn cancel(&self) {
        if self.syncing_in.lock().unwrap().is_none() {
            return;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        let pid = self.running.load(Ordering::SeqCst);
        if pid != 0 {
            process::kill_tree(pid).await;
        }
    }
}

/// How a run of the script went: Ok(Ok(its done line)) when it finished,
/// Ok(Err(message)) when it said it failed, Err(details) when it died.
type Outcome = std::result::Result<std::result::Result<serde_json::Value, String>, String>;

/// Reads the script's JSON lines, handing each progress line to `on_line`, until
/// one says it is done or failed: Some(Ok(done line)) or Some(Err(message)); None
/// if its output ended first.
async fn read_events<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
    on_line: impl Fn(&serde_json::Value),
) -> Option<std::result::Result<serde_json::Value, String>> {
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match value.get("event").and_then(|v| v.as_str()) {
            Some("progress") => on_line(&value),
            Some("done") => return Some(Ok(value)),
            Some("error") => {
                let message = value.get("message").and_then(|v| v.as_str());
                return Some(Err(message.unwrap_or("The sync failed.").to_string()));
            }
            _ => {}
        }
    }
    None
}

/// Keeps the last 40 lines of `stderr` in `tail` until it closes: read all along,
/// so the script never waits on a full pipe.
fn keep_tail(
    stderr: tokio::process::ChildStderr,
    tail: Arc<Mutex<std::collections::VecDeque<String>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut tail = tail.lock().unwrap();
            if tail.len() == 40 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    })
}

/// The packages `uv pip freeze` lists that neither [`REQUIREMENTS`] nor [`TORCH`] names.
fn unlisted(freeze: &str) -> Vec<String> {
    let wanted: std::collections::HashSet<String> =
        REQUIREMENTS.lines().chain(TORCH).filter_map(package_name).collect();
    freeze
        .lines()
        .filter_map(package_name)
        .filter(|name| !wanted.contains(name))
        .collect()
}

/// "Gradio_Client==1.0" → "gradio-client": a package's name as pip compares them.
fn package_name(line: &str) -> Option<String> {
    let name = line.split(['=', '<', '>', '!', '~', ';', '@', ' ']).next()?.trim();
    (!name.is_empty() && !name.starts_with(['#', '-'])).then(|| name.to_ascii_lowercase().replace(['_', '.'], "-"))
}

/// "14208, 16303" → the first card's free and total memory, in MB.
fn parse_memory(output: &str) -> Option<(u64, u64)> {
    let line = output.lines().find(|line| !line.trim().is_empty())?;
    let (free, total) = line.split_once(',')?;
    Some((free.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// What a sync waits to have free on a card of `total` MB: what it takes, or on
/// a smaller card, all but what Windows keeps of it.
fn vram_needed(total: u64) -> u64 {
    SYNC_VRAM_MB.min(total.saturating_sub(DESKTOP_VRAM_MB))
}

/// "NVIDIA GeForce RTX 5080, 16303" → the first card's name and memory in MB.
fn parse_gpu(output: &str) -> Option<(String, u64)> {
    let line = output.lines().find(|line| !line.trim().is_empty())?;
    let (name, mb) = line.rsplit_once(',')?;
    Some((name.trim().to_string(), mb.trim().parse().ok()?))
}

fn folder_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else { return 0 };
    entries
        .filter_map(std::result::Result::ok)
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => folder_size(&entry.path()),
            _ => entry.metadata().map(|meta| meta.len()).unwrap_or(0),
        })
        .sum()
}

/// A folder name no other sync has: the time and a counter.
fn work_id() -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    format!("{now:x}-{}", COUNT.fetch_add(1, Ordering::SeqCst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_graphics_card_nvidia_smi_lists() {
        assert_eq!(
            parse_gpu("NVIDIA GeForce RTX 5080, 16303\n"),
            Some(("NVIDIA GeForce RTX 5080".to_string(), 16303))
        );
        // The first card of two; a name with a comma in it.
        assert_eq!(
            parse_gpu("Quadro RTX 4000, Laptop, 8192\nNVIDIA GeForce GTX 1050, 2048\n"),
            Some(("Quadro RTX 4000, Laptop".to_string(), 8192))
        );
        assert_eq!(parse_gpu(""), None);
        assert_eq!(parse_gpu("No devices were found"), None);
    }

    #[test]
    fn reads_how_much_of_the_card_is_free_and_waits_only_for_what_it_can_have() {
        assert_eq!(parse_memory("14208, 16303\n"), Some((14208, 16303)));
        assert_eq!(parse_memory("512, 8192\n14000, 16303\n"), Some((512, 8192)));
        assert_eq!(parse_memory("[N/A], 8192"), None);
        assert_eq!(parse_memory(""), None);
        // A 16 GB card: what a sync takes. A smaller card: all but what Windows keeps.
        assert_eq!(vram_needed(16303), SYNC_VRAM_MB);
        assert_eq!(vram_needed(5500), 5500 - DESKTOP_VRAM_MB);
        assert_eq!(vram_needed(0), 0);
        // A 6 GB card can sync.
        assert!(MIN_VRAM_MB <= 6141 && vram_needed(6141) == SYNC_VRAM_MB);
    }

    #[test]
    fn an_older_install_loses_the_packages_these_dont_name() {
        let freeze = "qwen-asr==0.0.6\ntorch==2.11.0+cu128\ntorchaudio==2.11.0+cu128\ntransformers==4.57.6\n\
                      Gradio_Client==1.0\nsentence-transformers==5.7.0\nlibrosa==1.0.1\n";
        assert_eq!(unlisted(freeze), ["qwen-asr", "gradio-client", "librosa"]);
        // A fresh install loses nothing.
        let fresh = format!("{REQUIREMENTS}torch==2.11.0+cu128\ntorchaudio==2.11.0+cu128\n");
        assert!(unlisted(&fresh).is_empty());
        assert_eq!(package_name("hf_xet==1.8.2"), Some("hf-xet".into()));
        assert_eq!(
            package_name("zope.interface @ file:///x"),
            Some("zope-interface".into())
        );
        assert_eq!(package_name("-e ."), None);
    }

    #[test]
    fn the_requirements_pin_every_package_and_leave_pytorch_to_its_own_index() {
        for line in REQUIREMENTS.lines().filter(|line| !line.trim().is_empty()) {
            assert!(line.contains("=="), "not pinned: {line}");
            assert!(
                !line.starts_with("torch=="),
                "PyTorch comes from its CUDA index: {line}"
            );
        }
        assert!(SCRIPT.contains("def run(args, keep=False)"));
        assert!(SCRIPT.contains("def serve(models)"));
    }
}
