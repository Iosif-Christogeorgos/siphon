//! Converting a file on this PC (see `crate::local`): planned as a link's
//! video is, made by Siphon's own ffmpeg pass straight from the file, and
//! saved beside it under a name of its own.
//!
//! The file is only ever read. What is made is written under the job's own
//! marker (`local::partial_name`) and given a name no file has
//! (`unique_output`) once it is checked; nothing that moves, renames or
//! deletes a file is ever handed the original (see [`super::Made`]).

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use tauri::Manager;

use super::tracker::{Stage, Tracker};
use super::{free_space, work_dir, ChildEvent, Done, DownloadManager, Failure, JobContext, Note};
use crate::error::{AppError, ErrorKind, Result};
use crate::ffmpeg::{self, encoders::Hardware};
use crate::local::mkv::{
    self,
    edit::{AddedInput, Extras, TrackEdit},
};
use crate::local::{self, Grants, LocalFile, Original};
use crate::plan::{self, Choice, ReadFrom, Recipe, Trim};
use crate::process;
use crate::state::CapabilityCache;

/// How far before a part of a file reading starts: well before the key frame
/// before it, however far apart a file's key frames are (see `plan::ReadFrom`).
const READ_LEAD: f64 = 30.0;

/// What converting a file mostly takes. Each kind has its own number of
/// turns, so a batch of files never runs more at once than the PC takes
/// well; the rest wait their turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Load {
    /// Encoding video on the processor, which takes every core.
    Processor,
    /// Encoding video on the graphics card. Consumer cards take only a few
    /// encodes at once, and Siphon's downloads may be using it too.
    GraphicsCard,
    /// Encoding sound alone: light.
    Sound,
    /// Copying streams into another file type, or cutting a copy: the disk.
    Disk,
}

impl Load {
    fn of(recipe: &Recipe) -> Load {
        match recipe.video_encode() {
            Some(encode) if encode.hardware == Hardware::Software => Load::Processor,
            Some(_) => Load::GraphicsCard,
            None if recipe.encodes_audio() => Load::Sound,
            None => Load::Disk,
        }
    }

    /// How many of this kind run at once.
    fn turns(self) -> usize {
        match self {
            Load::Processor => 1,
            Load::GraphicsCard | Load::Disk => 2,
            Load::Sound => 4,
        }
    }
}

/// Who may convert a file now: each kind of load takes turns in the order
/// its conversions were started.
#[derive(Default)]
pub(super) struct FilesGate {
    waiting: VecDeque<(String, Load)>,
    running: HashMap<Load, usize>,
}

impl DownloadManager {
    /// Converts a file on this PC as `choice` says (`trim`: the part to
    /// keep, from the file's start) and returns what was made. Nothing is
    /// made when the file already is what was asked for, unless it is one of
    /// a batch for a device (`device`): then it goes in the batch's folder,
    /// converted, or copied as it is if it already plays there.
    pub(super) async fn run_file(
        &self,
        job: &JobContext<'_>,
        original: &Original,
        choice: &Choice,
        trim: Option<Trim>,
        device: bool,
    ) -> Result<Done> {
        job.emit(Tracker::queued());
        let video = local::read(job.app, job.bins, &original.key()).await?;
        let file = video
            .file
            .clone()
            .ok_or_else(|| AppError::internal("Siphon lost track of this file. Drop it on the window again."))?;
        let caps = job.app.state::<CapabilityCache>().get(job.bins).await;
        // A part is chosen from the file's start, and cut by its timestamps.
        let on_its_clock = trim.map(|trim| Trim {
            start: trim.start + file.start,
            end: trim.end + file.start,
        });
        let mut recipe = plan::plan(&video, choice, on_its_clock, &caps)?;
        // A part of the file is read from a little before it, not from the file's start.
        if let Some(cut) = recipe.cut() {
            let seek = (cut.start - file.start - READ_LEAD).max(0.0);
            if seek > 0.0 {
                let from = ReadFrom {
                    seek,
                    at: file.start + seek,
                };
                recipe.read_from = Some(from);
                if let Some(fallback) = recipe.fallback.as_deref_mut() {
                    fallback.read_from = Some(from);
                }
            }
        }
        if let Some(reason) = &recipe.blocked {
            return Err(AppError::new(ErrorKind::TooLong, reason.clone()));
        }
        let device = if device {
            original
                .folder()
                .and_then(|folder| local::device_folder(folder, choice))
        } else {
            None
        };
        if let Some(why) = local::nothing_to_do(&video, choice, &recipe) {
            // It already plays on the device: it joins the others as it is.
            if let Some(device) = &device {
                if !self.wait_for_turn(job.id, Load::Disk).await {
                    return Err(AppError::cancelled());
                }
                let copied = self.copy_file(job, original, device, &why).await;
                self.end_turn(Load::Disk);
                return copied;
            }
            // The window doesn't start such a conversion; should one come, it makes nothing.
            return Err(AppError::new(ErrorKind::Unsupported, why));
        }
        let load = Load::of(&recipe);
        if !self.wait_for_turn(job.id, load).await {
            return Err(AppError::cancelled());
        }
        let made = self
            .convert_file(job, original, &file, choice, &recipe, trim, device.as_deref())
            .await;
        self.end_turn(load);
        made
    }

    /// Where a file of a batch for a device goes: the batch's folder, made if
    /// missing (and whether it was made here, to be taken away again if
    /// nothing comes of it), or, if it can't be made or written to, a folder
    /// of the same name in the download folder, with a note.
    async fn device_place(&self, job: &JobContext<'_>, device: &Path) -> Result<Placed> {
        let made = !device.exists() && tokio::fs::create_dir(device).await.is_ok();
        if local::writable(device, job.id) {
            return Ok(Placed {
                folder: device.to_path_buf(),
                note: None,
                made: made.then(|| device.to_path_buf()),
            });
        }
        if made {
            let _ = tokio::fs::remove_dir(device).await;
        }
        let name = device.file_name().unwrap_or_default();
        let folder = job.output_dir().await?.join(name);
        let made = !folder.exists() && tokio::fs::create_dir(&folder).await.is_ok();
        Ok(Placed {
            note: Some(Note {
                text: format!(
                    "Saved in {} in your download folder, because the files' own folder can't be written to.",
                    name.to_string_lossy()
                ),
                label: "In download folder",
            }),
            made: made.then(|| folder.clone()),
            folder,
        })
    }

    /// Claims `name` in a batch's device folder for this job. A file already
    /// there, or another of the batch about to be, is kept: this one is left
    /// out with why, rather than replacing it or making a second of it.
    fn device_claim(&self, folder: &Path, name: &str, id: &str) -> Result<std::path::PathBuf> {
        let output = folder.join(name);
        if self.claim(&output, id) {
            return Ok(output);
        }
        let folder_name = folder.file_name().unwrap_or_default().to_string_lossy();
        Err(AppError::new(
            ErrorKind::AlreadyThere,
            format!("{folder_name} already has a file called {name}. It's kept as it is, and this file is left out."),
        ))
    }

    /// A file that already plays on a batch's device, copied into its folder
    /// as it is, under its own name, and checked to be whole before it gets
    /// that name. The original is only read.
    async fn copy_file(&self, job: &JobContext<'_>, original: &Original, device: &Path, why: &str) -> Result<Done> {
        let mut tracker = Tracker::converting();
        tracker.set_pass_stage(Stage::Copying);
        job.emit(tracker.on_convert(0.0));
        let place = self.device_place(job, device).await?;
        let copied = self.copy_into(job, original, &place.folder, &mut tracker).await;
        if copied.is_err() {
            place.take_back().await;
        }
        // "This already plays on Windows 11. Nothing to convert." → "This already plays on Windows 11. Copied as it is."
        let said = why.trim_end_matches(" Nothing to convert.");
        let note = place.note.unwrap_or(Note {
            text: format!("{said} Copied as it is, not converted."),
            label: "Copied",
        });
        Ok(Done::file(copied?, Some(note)))
    }

    async fn copy_into(
        &self,
        job: &JobContext<'_>,
        original: &Original,
        folder: &Path,
        tracker: &mut Tracker,
    ) -> Result<std::path::PathBuf> {
        let size = tokio::fs::metadata(original.path()).await?.len();
        if let Some(free) = free_space(folder) {
            let needs = size + 256 * 1024 * 1024;
            if free < needs {
                return Err(AppError::new(
                    ErrorKind::DiskFull,
                    format!(
                        "There isn't room for it on the disk: it needs about {}, and {} is free.",
                        size_text(needs),
                        size_text(free)
                    ),
                ));
            }
        }
        let output = self.device_claim(folder, &original.name(), job.id)?;
        let partial = local::partial_name(&output, job.id);
        let copied = self.copy_bytes(job, original.path(), &partial, size, tracker).await;
        if let Err(error) = copied {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(error);
        }
        tokio::fs::rename(&partial, &output).await?;
        Ok(output)
    }

    /// Copies `source` to `partial` a piece at a time, saying how far it is
    /// and stopping when the job is paused or cancelled; checked to be the
    /// whole file, and given the original's time of change, as Explorer's copy is.
    async fn copy_bytes(
        &self,
        job: &JobContext<'_>,
        source: &Path,
        partial: &Path,
        size: u64,
        tracker: &mut Tracker,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut from = tokio::fs::File::open(source).await?;
        let mut to = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(partial)
            .await?;
        let mut buffer = vec![0u8; 4 * 1024 * 1024];
        let mut done = 0u64;
        loop {
            if self.stop_of(job.id).is_some() {
                return Err(AppError::cancelled());
            }
            let read = from.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            to.write_all(&buffer[..read]).await?;
            done += read as u64;
            if size > 0 {
                job.emit(tracker.on_convert(done as f64 / size as f64));
            }
        }
        to.flush().await?;
        let to = to.into_std().await;
        to.sync_all()?;
        if let Ok(changed) = std::fs::metadata(source).and_then(|meta| meta.modified()) {
            let _ = to.set_modified(changed);
        }
        if to.metadata()?.len() != size || done != size {
            return Err(AppError::internal(
                "The copy came out shorter than the file. The file may have changed while it was copied: try again.",
            ));
        }
        Ok(())
    }

    /// Keeps the tracks of an MKV on this PC that `edit` says, copied as they
    /// are, in a file of the same name in an `Edited` folder beside it (or in
    /// the download folder, if that can't be written to). Checked to hold
    /// every track kept, the whole length, before it gets its name.
    pub(super) async fn run_tracks(&self, job: &JobContext<'_>, original: &Original, edit: &TrackEdit) -> Result<Done> {
        job.emit(Tracker::queued());
        let contents = mkv::inspect(job.bins, original).await?;
        let added = added_inputs(job, edit).await?;
        edit.check(&contents, &added)?;
        let made = match extras(job, edit, &contents).await {
            Ok(extras) => self.copy_in_turn(job, original, edit, &contents, &added, &extras).await,
            Err(error) => Err(error),
        };
        // Its chapters were written there for FFmpeg (`extras`), and are written
        // anew by another try: until 2026-11-27 they stayed, until a launch a day later.
        if let Ok(work) = work_dir(job.app, job.id) {
            let _ = tokio::fs::remove_dir_all(work).await;
        }
        made
    }

    /// The copy, once the disk is free for it.
    async fn copy_in_turn(
        &self,
        job: &JobContext<'_>,
        original: &Original,
        edit: &TrackEdit,
        contents: &mkv::Contents,
        added: &[AddedInput],
        extras: &Extras,
    ) -> Result<Done> {
        if self.wait_for_turn(job.id, Load::Disk).await {
            let made = self
                .keep_tracks(
                    job,
                    original,
                    TrackCopy {
                        extras,
                        edit,
                        contents,
                        added,
                    },
                )
                .await;
            self.end_turn(Load::Disk);
            made
        } else {
            Err(AppError::cancelled())
        }
    }

    async fn keep_tracks(&self, job: &JobContext<'_>, original: &Original, copy: TrackCopy<'_>) -> Result<Done> {
        let mut tracker = Tracker::converting();
        tracker.set_pass_stage(Stage::CopyingTracks);
        job.emit(tracker.on_convert(0.0));
        let edited = original.folder().map(|folder| folder.join(EDITED));
        let made_folder = match &edited {
            Some(folder) if !folder.exists() => tokio::fs::create_dir(folder).await.is_ok(),
            _ => false,
        };
        let (folder, note) = match edited.as_deref().filter(|folder| local::writable(folder, job.id)) {
            Some(folder) => (folder.to_path_buf(), None),
            None => (
                job.output_dir().await?,
                Some(Note {
                    text: "Saved in your download folder, because the file's own folder can't be written to."
                        .to_string(),
                    label: "In download folder",
                }),
            ),
        };
        let made = self.copy_tracks(job, original, copy, &folder, &mut tracker).await;
        // An `Edited` folder made for a copy that didn't come about is taken away again, if empty.
        if made.is_err() && made_folder {
            if let Some(edited) = &edited {
                let _ = tokio::fs::remove_dir(edited).await;
            }
        }
        Ok(Done::file(made?, note))
    }

    async fn copy_tracks(
        &self,
        job: &JobContext<'_>,
        original: &Original,
        copy: TrackCopy<'_>,
        folder: &Path,
        tracker: &mut Tracker,
    ) -> Result<std::path::PathBuf> {
        let TrackCopy {
            edit,
            contents,
            added,
            extras,
        } = copy;
        if let (Some(free), Some(needs)) = (free_space(folder), edit.size(contents, added)) {
            let needs = needs + needs / 50 + 256 * 1024 * 1024;
            if free < needs {
                return Err(AppError::new(
                    ErrorKind::DiskFull,
                    format!(
                        "There isn't room for it on the disk: it needs about {}, and {} is free.",
                        size_text(needs),
                        size_text(free)
                    ),
                ));
            }
        }
        // The original's name, as an MKV's if it becomes one ("Film.ts" → "Film.mkv").
        let name = match edit.muxer(contents, original.path()) {
            mkv::edit::Muxer::Matroska if !original.name().to_lowercase().ends_with(".mkv") => {
                format!("{}.mkv", original.stem())
            }
            _ => original.name(),
        };
        let output = self.unique_output(folder.join(name), job.id);
        let partial = local::partial_name(&output, job.id);
        let mut cmd = process::command(job.bins.ffmpeg());
        cmd.args(mkv::edit::args(
            original.path(),
            &partial,
            edit,
            contents,
            added,
            extras,
        ));
        let length = contents.duration;
        let started = std::time::Instant::now();
        let result = self
            .run_child(job.bins, job.id, cmd, |event| {
                if let (ChildEvent::Line(line), Some(length)) = (event, length) {
                    if let Some(done) = ffmpeg::parse_progress(line) {
                        job.emit(tracker.on_convert((done / length).min(1.0)));
                    }
                }
            })
            .await;
        let checked = match result {
            Ok(_) => check_copy(job, &partial, edit, contents, added).await,
            Err(Failure::Stopped(_)) => Err(AppError::cancelled()),
            Err(Failure::Exited(log)) => Err(AppError::internal("Copying the tracks failed.").with_details(log)),
            Err(Failure::Spawn(error)) => Err(error),
        };
        if let Err(error) = checked {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(error);
        }
        tokio::fs::rename(&partial, &output).await?;
        crate::log::line(
            job.app,
            &format!(
                "tracks of {}: kept {} of {}, added {}, {:.1} s",
                original.name(),
                edit.tracks.iter().filter(|kept| kept.from.is_none()).count(),
                contents.tracks.len(),
                edit.tracks.iter().filter(|kept| kept.from.is_some()).count(),
                started.elapsed().as_secs_f64()
            ),
        );
        Ok(output)
    }

    /// Waits until it is this conversion's turn for its kind of load.
    /// False if it was stopped while it waited.
    async fn wait_for_turn(&self, id: &str, load: Load) -> bool {
        self.files_gate
            .lock()
            .unwrap()
            .waiting
            .push_back((id.to_string(), load));
        loop {
            // Created before checking, so a signal between check and await isn't missed.
            let changed = self.gate_changed.notified();
            {
                let mut gate = self.files_gate.lock().unwrap();
                if self.stop_of(id).is_some() {
                    gate.waiting.retain(|(waiting, _)| waiting != id);
                    drop(gate);
                    self.gate_changed.notify_waiters();
                    return false;
                }
                let first = gate
                    .waiting
                    .iter()
                    .find(|(_, kind)| *kind == load)
                    .map(|(first, _)| first);
                let running = gate.running.get(&load).copied().unwrap_or(0);
                if first.is_some_and(|first| first == id) && running < load.turns() {
                    gate.waiting.retain(|(waiting, _)| waiting != id);
                    *gate.running.entry(load).or_default() += 1;
                    drop(gate);
                    self.gate_changed.notify_waiters();
                    return true;
                }
            }
            changed.await;
        }
    }

    fn end_turn(&self, load: Load) {
        if let Some(running) = self.files_gate.lock().unwrap().running.get_mut(&load) {
            *running = running.saturating_sub(1);
        }
        self.gate_changed.notify_waiters();
    }

    /// Makes the file beside the original (or in the download folder, if its
    /// own folder can't be written to), checked before it gets its name; or,
    /// for a batch for a device, in its folder (`device`), under its own name.
    #[allow(clippy::too_many_arguments)]
    async fn convert_file(
        &self,
        job: &JobContext<'_>,
        original: &Original,
        file: &LocalFile,
        choice: &Choice,
        recipe: &Recipe,
        trim: Option<Trim>,
        device: Option<&Path>,
    ) -> Result<Done> {
        let mut tracker = Tracker::converting();
        job.emit(tracker.on_convert(0.0));
        let place = match device {
            Some(device) => self.device_place(job, device).await?,
            None => match original.folder().filter(|folder| local::writable(folder, job.id)) {
                Some(folder) => Placed::beside(folder),
                None => Placed {
                    folder: job.output_dir().await?,
                    note: Some(Note {
                        text: "Saved in your download folder, because the file's own folder can't be written to."
                            .to_string(),
                        label: "In download folder",
                    }),
                    made: None,
                },
            },
        };
        let made = self
            .convert_into(
                job,
                original,
                file,
                choice,
                recipe,
                trim,
                device.is_some(),
                &place.folder,
                &mut tracker,
            )
            .await;
        if made.is_err() {
            place.take_back().await;
        }
        Ok(Done::file(made?, place.note))
    }

    #[allow(clippy::too_many_arguments)]
    async fn convert_into(
        &self,
        job: &JobContext<'_>,
        original: &Original,
        file: &LocalFile,
        choice: &Choice,
        recipe: &Recipe,
        trim: Option<Trim>,
        device: bool,
        folder: &Path,
        tracker: &mut Tracker,
    ) -> Result<std::path::PathBuf> {
        // A disk filled to the brim fails a conversion halfway, after minutes of it.
        if let (Some(free), Some(needs)) = (free_space(folder), room_needed(recipe)) {
            if free < needs {
                return Err(AppError::new(
                    ErrorKind::DiskFull,
                    format!(
                        "There isn't room for it on the disk: it needs about {}, and {} is free.",
                        size_text(needs),
                        size_text(free)
                    ),
                ));
            }
        }
        let output = if device {
            self.device_claim(
                folder,
                &local::device_name(&original.name(), Some(recipe.container.ext())),
                job.id,
            )?
        } else {
            let name = local::output_name(&original.stem(), choice, recipe, trim);
            self.unique_output(folder.join(name), job.id)
        };
        let partial = local::partial_name(&output, job.id);
        let work = work_dir(job.app, job.id)?;
        tokio::fs::create_dir_all(&work).await?;
        let made = if recipe.video.is_some() {
            self.make_video(job, recipe, original.path(), &output, &partial, &work, tracker)
                .await
        } else {
            self.make_sound(job, recipe, original.path(), &output, &partial, file, tracker)
                .await
        };
        // Only Siphon's own: the two-pass log, a smart cut's pieces.
        let _ = tokio::fs::remove_dir_all(&work).await;
        made?;
        Ok(output)
    }

    /// Video: copied into another file type, cut, or converted, by the steps
    /// a download's conversion takes. A copy for Share that comes out over
    /// the limit after all is converted.
    #[allow(clippy::too_many_arguments)]
    async fn make_video(
        &self,
        job: &JobContext<'_>,
        recipe: &Recipe,
        source: &Path,
        output: &Path,
        partial: &Path,
        work: &Path,
        tracker: &mut Tracker,
    ) -> Result<()> {
        let made = self
            .convert_checked(job, recipe, source, output, partial, work, tracker, None)
            .await;
        match (made, recipe.fallback.as_deref()) {
            (Err(error), Some(fallback))
                if error.kind == ErrorKind::TooLong && !recipe.encodes_video() && self.stop_of(job.id).is_none() =>
            {
                self.convert_checked(job, fallback, source, output, partial, work, tracker, None)
                    .await
            }
            (made, _) => made,
        }
    }

    /// Sound alone: copied or converted, with the file's tags, and its cover
    /// where the file type holds one.
    #[allow(clippy::too_many_arguments)]
    async fn make_sound(
        &self,
        job: &JobContext<'_>,
        recipe: &Recipe,
        source: &Path,
        output: &Path,
        partial: &Path,
        file: &LocalFile,
        tracker: &mut Tracker,
    ) -> Result<()> {
        // The part, from where it starts in the file.
        let cut = recipe.trim.map(|trim| (trim.start - file.start, trim.duration()));
        let mut cmd = process::command(job.bins.ffmpeg());
        cmd.args(ffmpeg::sound_args(recipe, source, partial, cut, file.cover));
        let mut written = None;
        let ran = self
            .run_child(job.bins, job.id, cmd, |event| {
                let ChildEvent::Line(line) = event else { return };
                if let Some(bytes) = ffmpeg::parse_written(line) {
                    written = Some(bytes);
                }
                if let (Some(done), Some(total)) = (ffmpeg::parse_progress(line), recipe.duration) {
                    let share = done / total;
                    if let Some(bytes) = written {
                        tracker.heading_for(bytes, share);
                    }
                    job.emit(tracker.on_convert(share));
                }
            })
            .await;
        let made = match ran {
            Ok(_) => self.check_converted(job, recipe, partial).await,
            Err(Failure::Stopped(_)) => Err(AppError::cancelled()),
            Err(Failure::Exited(log)) => Err(AppError::internal("Converting the sound failed.").with_details(log)),
            Err(Failure::Spawn(error)) => Err(error),
        };
        if let Err(error) = made {
            let _ = tokio::fs::remove_file(partial).await;
            return Err(error);
        }
        tokio::fs::rename(partial, output).await?;
        Ok(())
    }
}

/// The room a conversion needs on its disk: what it is likely to make, a
/// fifth more for a picture busier than expected, and a quarter of a
/// gigabyte to spare. None when the size can't be told.
/// The folder a file is made in, anything worth saying about where, and the
/// folder itself if it was made for it (a batch's device folder), to be taken
/// away again if nothing comes of it and it is empty.
struct Placed {
    folder: std::path::PathBuf,
    note: Option<Note>,
    made: Option<std::path::PathBuf>,
}

impl Placed {
    fn beside(folder: &Path) -> Self {
        Placed {
            folder: folder.to_path_buf(),
            note: None,
            made: None,
        }
    }

    /// Takes away the folder made for a file that didn't come about, if
    /// nothing else is in it: another of the batch may have written there since.
    async fn take_back(&self) {
        if let Some(made) = &self.made {
            let _ = tokio::fs::remove_dir(made).await;
        }
    }
}

/// Where a copy keeping some of an MKV's tracks goes, beside the original:
/// under the same name, which media servers read the title and episode from.
const EDITED: &str = "Edited";

/// A copy must hold every track kept, of the kinds and in the order chosen,
/// and the whole length: FFmpeg can finish without an error having written less.
/// What a copy of an MKV's tracks is made of: the edit, the MKV as read, and
/// the files it adds tracks from.
#[derive(Clone, Copy)]
struct TrackCopy<'a> {
    edit: &'a TrackEdit,
    contents: &'a mkv::Contents,
    added: &'a [AddedInput],
    extras: &'a Extras,
}

/// What else an edit puts in the copy: its chapters, written where the job
/// keeps its work for FFmpeg to read, and the fonts it attaches, found again
/// by their keys. An error if a font isn't there any more, or isn't a font.
async fn extras(job: &JobContext<'_>, edit: &TrackEdit, contents: &mkv::Contents) -> Result<Extras> {
    let mut extras = Extras::default();
    if let Some(chapters) = edit.chapter_list.as_ref().filter(|list| !list.is_empty()) {
        let folder = work_dir(job.app, job.id)?;
        tokio::fs::create_dir_all(&folder).await?;
        let path = folder.join("chapters.txt");
        let text = mkv::chapter_files::ffmetadata_of(chapters, contents.duration);
        tokio::fs::write(&path, text).await?;
        extras.chapters = Some(path);
    }
    for key in &edit.fonts {
        let font = job
            .app
            .state::<Grants>()
            .get(key)
            .ok_or_else(|| AppError::internal("Siphon lost track of a font to attach. Add it again."))?;
        let path = font.path().to_path_buf();
        let is_font = path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
            mkv::edit::FONTS
                .iter()
                .any(|(known, _)| known.eq_ignore_ascii_case(ext))
        });
        if !is_font {
            return Err(AppError::new(
                ErrorKind::Unsupported,
                format!("{} isn't a font Siphon can attach.", font.name()),
            ));
        }
        if !path.is_file() {
            return Err(AppError::new(
                ErrorKind::Unavailable,
                format!(
                    "{} isn't there any more. It may have been moved or deleted.",
                    font.name()
                ),
            ));
        }
        extras.fonts.push(path);
    }
    Ok(extras)
}

/// The files an edit adds tracks from, found again by their keys and read
/// (see `mkv::added`). An error if one isn't there any more.
async fn added_inputs(job: &JobContext<'_>, edit: &TrackEdit) -> Result<Vec<AddedInput>> {
    let mut inputs = Vec::new();
    for key in edit.added_keys() {
        let file =
            job.app.state::<Grants>().get(key).ok_or_else(|| {
                AppError::internal("Siphon lost track of a file whose tracks were added. Add it again.")
            })?;
        let path = file.path().to_path_buf();
        if !path.is_file() {
            return Err(AppError::new(
                ErrorKind::Unavailable,
                format!(
                    "{} isn't there any more. It may have been moved or deleted.",
                    file.name()
                ),
            ));
        }
        let contents = mkv::added::inspect(job.bins, &path)
            .await
            .map_err(|details| AppError::internal(format!("Couldn't read {}.", file.name())).with_details(details))?;
        let size = tokio::fs::metadata(&path).await.map(|meta| meta.len()).unwrap_or(0);
        inputs.push(AddedInput {
            key: key.to_string(),
            path,
            contents,
            size,
        });
    }
    Ok(inputs)
}

async fn check_copy(
    job: &JobContext<'_>,
    copy: &Path,
    edit: &TrackEdit,
    original: &mkv::Contents,
    added: &[AddedInput],
) -> Result<()> {
    let problem = match mkv::inspect_path(job.bins, copy).await {
        Err(why) => Some(format!("ffprobe couldn't read it: {why}")),
        Ok(made) => {
            let kinds: Vec<mkv::Kind> = made.tracks.iter().map(|track| track.kind).collect();
            let short = match (original.duration, made.duration) {
                (Some(wanted), Some(got)) => got < wanted - 2.0_f64.max(wanted * 0.001),
                (Some(_), None) => true,
                _ => false,
            };
            if kinds != edit.kinds(original, added) {
                Some(format!("it holds {kinds:?}, not {:?}", edit.kinds(original, added)))
            } else if short {
                Some(format!("it lasts {:?} s of {:?}", made.duration, original.duration))
            } else {
                None
            }
        }
    };
    match problem {
        Some(why) => Err(AppError::internal("The copy came out wrong, so it wasn't kept.")
            .with_details(format!("{}: {why}", copy.display()))),
        None => Ok(()),
    }
}

fn room_needed(recipe: &Recipe) -> Option<u64> {
    let likely = recipe.estimated_size()?;
    Some(likely + likely / 5 + 256 * 1024 * 1024)
}

/// "1.2 GB", "350 MB", in the units the window shows sizes in.
fn size_text(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{} MB", mb.round().max(1.0))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::plan::codecs::{AudioCodec, Container, VideoCodec};
    use crate::plan::{AudioAction, AudioStep, Badge, VideoAction, VideoEncode, VideoStep};

    /// Where a conversion of the file at `original` writes until it is checked.
    fn partial_beside(original: &Path, output_name: &str, job_id: &str) -> PathBuf {
        local::partial_name(&original.with_file_name(output_name), job_id)
    }

    fn recipe(video: Option<VideoAction>, audio: Option<AudioAction>) -> Recipe {
        Recipe {
            video: video.map(|action| VideoStep {
                format_id: "file".into(),
                source: VideoCodec::H264,
                lines: 1080,
                width: Some(1920),
                height: Some(1080),
                fps: Some(30.0),
                hdr: false,
                size: None,
                kbps: None,
                action,
            }),
            audio: audio.map(|action| AudioStep {
                format_id: Some("file".into()),
                source: AudioCodec::Aac,
                source_kbps: Some(128.0),
                size: None,
                action,
            }),
            container: Container::Mp4,
            strip_audio: false,
            reason: None,
            promise: String::new(),
            hints: Vec::new(),
            duration: Some(60.0),
            trim: None,
            source_fraction: 1.0,
            badge: Badge::Lossless,
            size_limit: None,
            fits: None,
            blocked: None,
            section_request_size: None,
            fallback: None,
            cut_encode: None,
            subtitles: None,
            chat: None,
            measured: Default::default(),
            read_from: None,
            tracks: Default::default(),
        }
    }

    #[test]
    fn each_kind_of_conversion_waits_for_its_own_kind_of_turn() {
        let encode = |hardware| {
            VideoAction::Encode(VideoEncode {
                codec: VideoCodec::H264,
                hardware,
                bitrate_kbps: None,
                scale_lines: None,
                max_fps: None,
                fast: false,
                max_kbps: None,
            })
        };
        let mp3 = AudioAction::Encode {
            codec: AudioCodec::Mp3,
            bitrate_kbps: Some(192),
            stereo: false,
        };
        let copy = Some(AudioAction::Copy);
        assert_eq!(
            Load::of(&recipe(Some(encode(Hardware::Software)), copy.clone())),
            Load::Processor
        );
        assert_eq!(
            Load::of(&recipe(Some(encode(Hardware::Nvenc)), copy.clone())),
            Load::GraphicsCard
        );
        assert_eq!(Load::of(&recipe(None, Some(mp3.clone()))), Load::Sound);
        assert_eq!(Load::of(&recipe(Some(VideoAction::Copy), Some(mp3))), Load::Sound);
        assert_eq!(Load::of(&recipe(Some(VideoAction::Copy), copy)), Load::Disk);
        assert_eq!(Load::Processor.turns(), 1);
    }

    #[tokio::test]
    async fn conversions_of_one_kind_take_turns_in_order_while_others_go_by() {
        let manager = std::sync::Arc::new(DownloadManager::default());
        for id in ["a", "b", "c", "d"] {
            manager.register_file(id);
        }
        // The processor's one turn is taken by "a"; "b" waits for it, but
        // "c", a copy, goes ahead of it.
        assert!(manager.wait_for_turn("a", Load::Processor).await);
        let waiting = {
            let manager = std::sync::Arc::clone(&manager);
            tokio::spawn(async move { manager.wait_for_turn("b", Load::Processor).await })
        };
        tokio::task::yield_now().await;
        assert!(manager.wait_for_turn("c", Load::Disk).await);
        assert!(!waiting.is_finished());
        // A conversion stopped while it waits gives up its place.
        let stopped = {
            let manager = std::sync::Arc::clone(&manager);
            tokio::spawn(async move { manager.wait_for_turn("d", Load::Processor).await })
        };
        tokio::task::yield_now().await;
        manager.cancel("d").await;
        assert!(!stopped.await.unwrap());
        // "a" is done: "b" has its turn.
        manager.end_turn(Load::Processor);
        assert!(waiting.await.unwrap());
        assert!(manager.files_gate.lock().unwrap().waiting.is_empty());
    }

    #[test]
    fn a_conversion_needs_room_for_what_it_makes_and_some_to_spare() {
        let mut copy = recipe(Some(VideoAction::Copy), Some(AudioAction::Copy));
        copy.video.as_mut().unwrap().size = Some(1024 * 1024 * 1024);
        // A file's sound is in its one format, counted with the picture.
        copy.audio.as_mut().unwrap().format_id = None;
        assert_eq!(room_needed(&copy), Some(1024 * 1024 * 1024 * 6 / 5 + 256 * 1024 * 1024));
        assert_eq!(size_text(1024 * 1024 * 1024 * 6 / 5), "1.2 GB");
        assert_eq!(size_text(350 * 1024 * 1024), "350 MB");
        assert_eq!(size_text(10), "1 MB");
    }

    #[test]
    fn what_a_conversion_writes_is_never_the_file_it_reads() {
        let original = Path::new(r"C:\Videos\Clip.mp4");
        // Even made for Max quality, into its own file type, under its own name:
        // the finished name is free (see `unique_output`), and the one it is
        // written under meanwhile carries the job's marker.
        let partial = partial_beside(original, "Clip.mp4", "1a2b3c4d");
        assert_ne!(partial, original);
        assert_eq!(partial, Path::new(r"C:\Videos\Clip.siphon-1a2b3c4d.mp4"));
        let manager = DownloadManager::default();
        let dir = std::env::temp_dir().join(format!("siphon-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let taken = dir.join("Clip.mp4");
        std::fs::write(&taken, b"the user's").unwrap();
        assert_eq!(manager.unique_output(taken.clone(), "job"), dir.join("Clip (2).mp4"));
        assert_eq!(std::fs::read(&taken).unwrap(), b"the user's");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
