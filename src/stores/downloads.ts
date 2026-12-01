import { useMemo } from "react";
import { create } from "zustand";
import { useShallow } from "zustand/react/shallow";
import { ipc, isFileKey, toAppError } from "@/lib/ipc";
import { queryClient } from "@/lib/queryClient";
import type { AppError, Choice, DownloadEvent, Place, Progress, RecordRequest, TrackEdit, Trim } from "@/types";

/** `left_out`: a file of a batch for a device that wasn't converted (it can't be read, or can't meet the limit), said in Activity. */
export type DownloadStatus = "queued" | "running" | "paused" | "finished" | "failed" | "left_out";

/** What a download is of: enough to start it and to show it in the queue. */
export interface DownloadSource {
  url: string;
  title: string;
  thumbnail: string | null;
  /** The video was found with the site's sign-in: the download uses it too. */
  with_account?: boolean;
}

export interface Download extends DownloadSource {
  id: string;
  choice: Choice;
  trim: Trim | null;
  /** A playlist video's folder and number, sent again on every resume. Missing on downloads from before 0.11. */
  place?: Place | null;
  status: DownloadStatus;
  progress: Progress;
  /** Set once finished. */
  path: string | null;
  size: number | null;
  /** When it finished (ms since 1970). Missing on downloads finished before 0.11. */
  finishedAt?: number;
  /** Set once failed. */
  error: AppError | null;
  /** Download with the site's sign-in (its video needed it, or the user asked). */
  account?: boolean;
  /** A live recording: records the stream (waiting for it to start) instead of downloading a file. */
  record?: RecordRequest | null;
  /** An MKV on this PC: these of its tracks are kept, instead of converting it. */
  tracks?: TrackEdit | null;
  /** Something worth saying about the finished file (why a recording was kept as recorded, or that the disk filled up). */
  note?: string;
  /** A recording kept as it was recorded, not made into the preset's file. Missing on recordings finished before 0.13.1. */
  asRecorded?: boolean;
  /** `note` in a word or two, for the list ("No subtitles"); a recording's notes go by `asRecorded`. */
  noteLabel?: string;
  /** A recording Siphon's closing cut short, finished once it started again. */
  recovered?: boolean;
  /** The list row it took over (Download again), so the row moves rather than leaving and coming back. */
  row?: string;
  /** A file on this PC in a batch for a device: it goes in the batch's folder (see `DownloadRequest.device`). */
  device?: boolean;
}

interface DownloadsState {
  byId: Record<string, Download>;
  /** Ids in the order they were added. */
  order: string[];
  /** Adds a download to the queue (a recording starts at once) and returns its id. */
  start: (
    source: DownloadSource,
    choice: Choice,
    trim: Trim | null,
    place?: Place | null,
    record?: RecordRequest | null,
    tracks?: TrackEdit | null,
    device?: boolean,
  ) => string;
  /**
   * Says in the list that a file of a batch for a device was left out of its
   * folder, and why (`error`): it can't be read, or can't meet the limit.
   * Nothing is started.
   */
  leaveOut: (source: DownloadSource, choice: Choice, error: AppError) => void;
  /** Ends a recording there and makes it into its file. */
  stop: (id: string) => void;
  /** Shows the recordings the backend is finishing after Siphon closed mid-recording. */
  recover: () => Promise<void>;
  /** Stops a download but keeps what it has fetched. */
  pause: (id: string) => void;
  /** Continues a paused download where it stopped. */
  resume: (id: string) => void;
  /** Starts a failed download again; it carries on from what it had fetched. `account` uses the site's sign-in from now on. */
  retry: (id: string, account?: boolean) => void;
  /**
   * Downloads a finished download's video again as it was (its quality, part
   * and sign-in), for when its file is gone. The new download takes its row.
   */
  again: (id: string) => void;
  /** Takes a download off the list, stopping it and deleting partial files if needed. */
  remove: (id: string) => void;
  /** Takes every finished download, and every file left out, off the list (the files stay). */
  clearFinished: () => void;
  /** Resumes every paused download. */
  resumeAll: () => void;
  apply: (event: DownloadEvent) => void;
}

const WAITING: Progress = { stage: "queued", fraction: 0, speed: null, eta: null };

/** Where the list is kept between sessions (the backend keeps the files; see `forget_other_downloads`). */
const STORAGE_KEY = "siphon.downloads";
/** The most finished downloads kept in the list; older ones drop off. */
const MAX_FINISHED = 200;

interface SavedList {
  byId: Record<string, Download>;
  order: string[];
}

/**
 * The list from the last session. Downloads that were running or waiting
 * when Siphon closed were paused by it (their files are kept), so they come
 * back paused, ready to resume.
 */
function restore(): SavedList {
  try {
    const saved = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "null") as SavedList | null;
    if (!saved || !Array.isArray(saved.order) || typeof saved.byId !== "object") return { byId: {}, order: [] };
    const order = saved.order.filter((id) => saved.byId[id]?.id === id);
    const byId: Record<string, Download> = {};
    for (const id of order) {
      const download = saved.byId[id] as Download;
      byId[id] = isActive(download)
        ? { ...download, status: "paused", progress: { ...download.progress, speed: null, eta: null } }
        : download;
    }
    return { byId, order };
  } catch {
    return { byId: {}, order: [] };
  }
}

/** Writes the list, keeping only the newest finished downloads (and files left out). */
function persist({ byId, order }: SavedList) {
  const finished = order.filter((id) => byId[id]?.status === "finished" || byId[id]?.status === "left_out");
  const dropped = new Set(finished.slice(0, Math.max(0, finished.length - MAX_FINISHED)));
  const kept = order.filter((id) => !dropped.has(id));
  try {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({ order: kept, byId: Object.fromEntries(kept.map((id) => [id, byId[id]])) }),
    );
  } catch {
    // Storage full or unavailable: the list just won't outlive this session.
  }
}

/**
 * Whether a download can be made again from its link: not a file on this PC
 * (it may be gone too) and not a recording (the stream it recorded has ended).
 */
export const canDownloadAgain = (download: Download) => !isFileKey(download.url) && !download.record;

export const isActive = (download: Download) => download.status === "queued" || download.status === "running";

/**
 * How downloads ended while `recover` waited for the backend's answer. A
 * recording with nothing in it fails at once, often before that answer
 * arrives, and marking it as being finished afterwards would leave it so
 * for good. They are applied again once the recovered rows are in place.
 */
let endedWhileRecovering: DownloadEvent[] | null = null;

export const useDownloads = create<DownloadsState>((set, get) => {
  const patch = (id: string, changes: Partial<Download>) => {
    const current = get().byId[id];
    if (current) set({ byId: { ...get().byId, [id]: { ...current, ...changes } } });
  };
  const drop = (ids: string[]) => {
    const gone = new Set(ids);
    set({
      byId: Object.fromEntries(Object.entries(get().byId).filter(([id]) => !gone.has(id))),
      order: get().order.filter((id) => !gone.has(id)),
    });
  };
  /**
   * Hands a download to the backend. Under an id it has seen before, the
   * backend carries on from the files that download left when it was paused
   * or failed.
   */
  const submit = (download: Download) => {
    const { id, url, choice, trim, place = null, account = false, record = null, tracks = null, device = false } = download;
    ipc
      .startDownload({ id, url, choice, trim, place, account, record, tracks, device })
      .catch((error) => patch(id, { status: "failed", error: toAppError(error) }));
  };

  return {
    ...restore(),

    start: (source, choice, trim, place = null, record = null, tracks = null, device = false) => {
      const download: Download = {
        ...source,
        id: crypto.randomUUID(),
        choice,
        trim,
        place,
        record,
        tracks,
        device,
        status: "queued",
        progress: WAITING,
        path: null,
        size: null,
        error: null,
        account: source.with_account ?? false,
      };
      set({ byId: { ...get().byId, [download.id]: download }, order: [...get().order, download.id] });
      submit(download);
      return download.id;
    },

    leaveOut: (source, choice, error) => {
      const download: Download = {
        ...source,
        id: crypto.randomUUID(),
        choice,
        trim: null,
        device: true,
        status: "left_out",
        progress: WAITING,
        path: null,
        size: null,
        error,
        finishedAt: Date.now(),
      };
      set({ byId: { ...get().byId, [download.id]: download }, order: [...get().order, download.id] });
    },

    pause: (id) => void ipc.pauseDownload(id),

    stop: (id) => void ipc.stopRecording(id),

    recover: async () => {
      endedWhileRecovering = [];
      const recovered = await ipc.recoverRecordings().catch(() => []);
      // A second call while this one waited (React runs effects twice in development) has taken the list already.
      const ended = endedWhileRecovering ?? [];
      endedWhileRecovering = null;
      for (const recording of recovered) {
        const progress: Progress = { stage: "finalizing", fraction: 0, speed: null, eta: null };
        const known = get().byId[recording.id];
        if (known) {
          patch(recording.id, { status: "running", progress, recovered: true });
          continue;
        }
        // The list lost it (cleared storage): it comes back so its file isn't a surprise.
        const download: Download = {
          id: recording.id,
          url: recording.url,
          title: recording.title,
          thumbnail: recording.thumbnail,
          choice: {
            mode: "preset",
            target: "max",
            quality: null,
            tier: null,
            music_format: "mp3",
            subtitles: null,
            chat: null,
          },
          trim: null,
          record: { from_start: false },
          status: "running",
          progress,
          path: null,
          size: null,
          error: null,
          recovered: true,
        };
        set({ byId: { ...get().byId, [download.id]: download }, order: [...get().order, download.id] });
      }
      const ids = new Set(recovered.map((recording) => recording.id));
      for (const event of ended) {
        if (ids.has(event.id)) get().apply(event);
      }
    },

    resume: (id) => {
      const download = get().byId[id];
      if (download?.status !== "paused") return;
      // Keep the fraction it reached, so the bar doesn't jump back while it waits.
      patch(id, { status: "queued", progress: { ...download.progress, stage: "queued", speed: null, eta: null } });
      submit(download);
    },

    retry: (id, account) => {
      const download = get().byId[id];
      if (download?.status !== "failed") return;
      const next = { ...download, account: download.account || account === true };
      patch(id, {
        status: "queued",
        progress: { ...download.progress, stage: "queued", speed: null, eta: null },
        error: null,
        account: next.account,
      });
      submit(next);
    },

    again: (id) => {
      const old = get().byId[id];
      if (old?.status !== "finished" || !canDownloadAgain(old)) return;
      const download: Download = {
        id: crypto.randomUUID(),
        url: old.url,
        title: old.title,
        thumbnail: old.thumbnail,
        with_account: old.with_account,
        choice: old.choice,
        trim: old.trim,
        place: old.place ?? null,
        status: "queued",
        progress: WAITING,
        path: null,
        size: null,
        error: null,
        account: old.account ?? false,
        row: old.row ?? old.id,
      };
      // At the end, as any new download: the list shows waiting ones in the order they start.
      set({ byId: { ...get().byId, [download.id]: download }, order: [...get().order, download.id] });
      drop([id]);
      submit(download);
    },

    remove: (id) => {
      const download = get().byId[id];
      if (!download) return;
      // The backend stops it if it runs, and deletes what a paused or failed one left behind.
      if (download.status !== "finished" && download.status !== "left_out") void ipc.cancelDownload(id);
      drop([id]);
    },

    clearFinished: () =>
      drop(get().order.filter((id) => get().byId[id]?.status === "finished" || get().byId[id]?.status === "left_out")),

    resumeAll: () => {
      for (const id of get().order) get().resume(id);
    },

    apply: (event) => {
      if (endedWhileRecovering && event.type !== "progress") endedWhileRecovering.push(event);
      switch (event.type) {
        case "progress": {
          const { type: _type, id, ...progress } = event;
          // A resumed download reports from zero until yt-dlp finds its partial
          // file; the bar stays where it was instead of jumping back. A
          // recording is never resumed, and finishing one counts each of its
          // steps from zero (its chat, then the drawing of it): kept from
          // going back, the drawing sat at the chat's 100% (2026-11-23).
          const known = get().byId[id];
          const reached = known?.record ? 0 : (known?.progress.fraction ?? 0);
          patch(id, {
            status: progress.stage === "queued" ? "queued" : "running",
            progress: { ...progress, fraction: Math.max(progress.fraction, reached) },
          });
          break;
        }
        case "finished":
          patch(event.id, {
            status: "finished",
            path: event.path,
            size: event.size,
            note: event.note,
            noteLabel: event.note_label,
            asRecorded: event.as_recorded === true,
            recovered: event.recovered || get().byId[event.id]?.recovered,
            finishedAt: Date.now(),
            progress: { stage: "finishing", fraction: 1, speed: null, eta: null },
          });
          // A file now in a batch's device folder: planned again, the list says it is there.
          if (get().byId[event.id]?.device) {
            void queryClient.invalidateQueries({ queryKey: ["plan", get().byId[event.id]?.url] });
          }
          break;
        case "failed":
          // A file of its name already in a batch's folder: left out on purpose, as the list said it would be.
          patch(event.id, {
            status: event.error.kind === "already_there" ? "left_out" : "failed",
            error: event.error,
            ...(event.error.kind === "already_there" && { finishedAt: Date.now() }),
          });
          break;
        case "paused":
          patch(event.id, { status: "paused" });
          break;
        case "cancelled":
          drop([event.id]);
          break;
      }
    },
  };
});

// Saved a moment after each change (progress changes often), and at once when asked.
let saveTimer: number | undefined;
export function saveDownloadsNow() {
  window.clearTimeout(saveTimer);
  persist(useDownloads.getState());
}
useDownloads.subscribe(() => {
  window.clearTimeout(saveTimer);
  saveTimer = window.setTimeout(saveDownloadsNow, 1000);
});
window.addEventListener("pagehide", saveDownloadsNow);

/** Several downloads started together (one per trimmed part), seen as one. */
export interface DownloadGroup extends Download {
  ids: string[];
  /** How many downloads the group holds. */
  count: number;
}

/**
 * Folds the downloads with these ids into one status. In order of priority:
 * running while any runs, queued while any waits, then failed, paused, finished.
 */
export function useDownloadGroup(ids: string[]): DownloadGroup | undefined {
  const downloads = useDownloads(
    useShallow((state) => ids.map((id) => state.byId[id]).filter((download) => download !== undefined)),
  );
  return useMemo(() => {
    const first = downloads[0];
    if (!first) return undefined;
    const find = (status: DownloadStatus) => downloads.find((download) => download.status === status);
    const lead = find("running") ?? find("queued") ?? find("failed") ?? find("paused") ?? first;
    const sizes = downloads.map((download) => download.size);
    return {
      ...lead,
      ids: downloads.map((download) => download.id),
      count: downloads.length,
      progress: {
        ...lead.progress,
        fraction: downloads.reduce((sum, download) => sum + download.progress.fraction, 0) / downloads.length,
        // One clip's size says nothing about the others'.
        heading_for: downloads.length === 1 ? lead.progress.heading_for : undefined,
      },
      path: first.path,
      size: sizes.every((size) => size !== null) ? sizes.reduce((sum, size) => sum + size, 0) : null,
      error: find("failed")?.error ?? null,
    };
  }, [downloads]);
}

/** How many downloads are waiting or running, for the title-bar badge. */
export const selectActiveCount = (state: DownloadsState) =>
  state.order.reduce((count, id) => count + (state.byId[id] && isActive(state.byId[id]) ? 1 : 0), 0);
