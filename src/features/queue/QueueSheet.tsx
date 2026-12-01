import {
  ArrowDownToLine,
  AudioLines,
  Check,
  CircleAlert,
  CircleMinus,
  FileX,
  FolderOpen,
  HardDrive,
  ImageOff,
  Inbox,
  Info,
  LogIn,
  Pause,
  Play,
  RotateCw,
  Scissors,
  Square,
  Trash2,
  Unplug,
  X,
} from "lucide-react";
import { AnimatePresence, motion } from "motion/react";
import { type ReactNode, useRef } from "react";
import { Button } from "@/components/ui/button";
import { Sheet } from "@/components/ui/sheet";
import { Hint } from "@/components/ui/tooltip";
import { formatBytes, formatDuration, formatEta, formatSpan, formatSpeed, formatStreamSpeed } from "@/lib/format";
import { isFileKey } from "@/lib/ipc";
import { spring } from "@/lib/motion";
import { openDownloaded, useFilePresence } from "@/lib/presence";
import { formatPercent, isBusy, isLive, STAGE_LABELS } from "@/lib/stages";
import { formatShortTimecode, formatTimecode } from "@/lib/time";
import { cn } from "@/lib/utils";
import { canDownloadAgain, type Download, useDownloads } from "@/stores/downloads";
import { signInSuggested } from "@/stores/signIn";
import { useUi } from "@/stores/ui";
import type { FilePresence, Stage } from "@/types";

/** Where each status sits in the list: what is happening now on top, history below. */
const STATUS_ORDER: Record<Download["status"], number> = {
  running: 0,
  queued: 1,
  paused: 2,
  failed: 3,
  // With the finished files of its batch, which it was started beside.
  left_out: 4,
  finished: 4,
};

/**
 * The download queue: everything started this session. Running downloads
 * come first, then the ones waiting (in the order they will start), then
 * paused, failed and finished ones (newest first).
 */
export function QueueSheet() {
  const open = useUi((state) => state.panel === "downloads");
  const closePanel = useUi((state) => state.closePanel);
  const order = useDownloads((state) => state.order);
  const byId = useDownloads((state) => state.byId);
  const clearFinished = useDownloads((state) => state.clearFinished);
  const resumeAll = useDownloads((state) => state.resumeAll);

  const downloads = order
    .map((id, index) => ({ download: byId[id], index }))
    .filter((entry): entry is { download: Download; index: number } => entry.download !== undefined)
    .sort((a, b) => {
      const group = STATUS_ORDER[a.download.status] - STATUS_ORDER[b.download.status];
      if (group !== 0) return group;
      // Waiting and running: first in, first out. History: newest first.
      return a.download.status === "queued" || a.download.status === "running" ? a.index - b.index : b.index - a.index;
    })
    .map((entry) => entry.download);
  const hasFinished = downloads.some((download) => download.status === "finished" || download.status === "left_out");
  // Whether each finished file is still there, asked whenever the panel opens or Siphon comes back to the front.
  const paths = downloads.flatMap((download) => (download.status === "finished" && download.path ? [download.path] : []));
  const presence = useFilePresence(paths, { enabled: open, focus: true });
  const where = new Map(paths.map((path, index) => [path, presence.data?.[index]]));
  // An answer from before a download finished says nothing about its file: downloaded
  // again under the name it had, it would flash as missing until the next answer.
  const presenceOf = (download: Download) =>
    download.path && presence.dataUpdatedAt >= (download.finishedAt ?? 0) ? where.get(download.path) : undefined;
  const paused = downloads.filter((download) => download.status === "paused").length;

  return (
    <Sheet open={open} onOpenChange={(next) => !next && closePanel()} title="Activity">
      {downloads.length === 0 ? (
        <div className="flex flex-col items-center gap-2 pt-24 text-center text-muted-foreground">
          <Inbox className="size-6 text-subtle-foreground" strokeWidth={1.5} />
          <p className="max-w-64 text-[13px] text-balance">Nothing here yet. Downloads, recordings and files you convert show up in this list.</p>
        </div>
      ) : (
        <>
          <ul className="-mx-2">
            <AnimatePresence initial={false}>
              {downloads.map((download) => (
                <motion.li
                  // A download made again keeps the row it took over, which moves to where it now belongs.
                  key={download.row ?? download.id}
                  layout
                  initial={{ opacity: 0, height: 0 }}
                  animate={{ opacity: 1, height: "auto" }}
                  exit={{ opacity: 0, height: 0 }}
                  transition={spring}
                  className="overflow-hidden"
                >
                  <QueueItem download={download} presence={presenceOf(download)} />
                </motion.li>
              ))}
            </AnimatePresence>
          </ul>
          {(hasFinished || paused > 1) && (
            <div className="mt-3 flex justify-end gap-1">
              {paused > 1 && (
                <Button variant="ghost" size="sm" onClick={resumeAll}>
                  <Play /> Resume all
                </Button>
              )}
              {hasFinished && (
                <Button variant="ghost" size="sm" onClick={clearFinished}>
                  Clear finished
                </Button>
              )}
            </div>
          )}
        </>
      )}
    </Sheet>
  );
}

/** A finished download's file that isn't where Siphon saved it: gone, or on a drive that isn't connected. */
type Missing = Exclude<FilePresence, { state: "here" }>;

function QueueItem({ download, presence }: { download: Download; presence: FilePresence | undefined }) {
  const { again, pause, resume, remove, stop } = useDownloads.getState();
  const { status, progress } = download;
  // Until the files have been checked, a finished one is taken as there.
  const missing: Missing | null = status === "finished" && presence && presence.state !== "here" ? presence : null;
  const active = status === "queued" || status === "running";
  const text = useRef<HTMLDivElement>(null);
  // A recording has no Pause: on air it has Stop, which keeps what it recorded.
  const onAir = download.record && active && (progress.stage === "recording" || progress.stage === "reconnecting");
  // Being finished, which may start by fetching the chat from before Record.
  const finishing = download.record && active && (progress.stage === "finalizing" || progress.stage === "chat");

  return (
    <div className="group relative flex gap-3 rounded-xl px-2 py-2.5 transition-colors hover:bg-accent">
      <div className="relative aspect-video w-16 shrink-0 self-start overflow-hidden rounded-md bg-muted">
        {download.thumbnail ? (
          <img
            src={download.thumbnail}
            alt=""
            draggable={false}
            referrerPolicy="no-referrer"
            className={cn("size-full object-cover transition-[filter,opacity] duration-500", missing && "opacity-35 grayscale")}
          />
        ) : (
          !missing && (
            <div className="grid size-full place-items-center text-subtle-foreground">
              {/* A file on this PC without a picture is a sound file, unless it couldn't be read. */}
              {isFileKey(download.url) && status !== "left_out" ? (
                <AudioLines className="size-3.5" />
              ) : (
                <ImageOff className="size-3.5" />
              )}
            </div>
          )
        )}
        {missing && (
          // On a soft disc, so the mark reads over a bright picture as over a dark one.
          <div className="absolute inset-0 grid place-items-center">
            <span className="grid size-5 place-items-center rounded-full bg-sheet/85 text-muted-foreground shadow-xs">
              <MissingIcon missing={missing} className="size-3" />
            </span>
          </div>
        )}
      </div>

      <Hint
        // The whole title and status, but only when the row had to leave some of it out.
        // A file name or folder with no spaces breaks anywhere rather than running out of the box.
        label={
          <>
            <span className="block font-medium wrap-anywhere">{download.title}</span>
            <span className="block text-muted-foreground wrap-anywhere">
              {missing ? whyMissing(missing, download.path) : fullStatus(download)}
            </span>
          </>
        }
        className="max-w-72"
        side="bottom"
        // A missing file always says why; other rows only when they had to leave something out.
        when={() => missing !== null || isCutOff(text.current)}
      >
        <div ref={text} className="min-w-0 flex-1">
          <p
            className={cn(
              "line-clamp-2 text-[13px] leading-snug font-medium wrap-break-word transition-colors duration-500",
              missing && "text-muted-foreground",
            )}
          >
            {download.title}
          </p>
          {status === "failed" ? (
            // An error needs room to be read.
            <p className="mt-0.5 line-clamp-3 text-xs text-destructive">
              <CircleAlert className="mr-1 inline size-3 align-[-1.5px]" />
              {download.error?.message ?? "Failed"}
            </p>
          ) : status === "left_out" ? (
            // Amber, not red: nothing went wrong, the file was left out on purpose, and why.
            <p className="mt-0.5 line-clamp-3 text-xs text-muted-foreground">
              <CircleMinus className="mr-1 inline size-3 align-[-1.5px] text-caution-foreground" />
              {download.error?.message ?? "Left out"}
            </p>
          ) : (
            // One line of pieces, most important first: a piece that doesn't fit wraps
            // onto the hidden second line, so it is left out whole instead of cut in half.
            <p
              className={cn(
                "mt-0.5 flex h-4 flex-wrap content-start items-center overflow-hidden text-xs leading-4 tabular-nums",
                missing ? "text-subtle-foreground" : "text-muted-foreground",
              )}
            >
              {statusPieces(download, missing).map((piece, index) => (
                <span key={piece.key} className="flex max-w-full items-center gap-1 whitespace-nowrap [&_svg]:size-3 [&_svg]:shrink-0">
                  {index > 0 && <span aria-hidden className="ml-1 text-subtle-foreground">·</span>}
                  {piece.node}
                </span>
              ))}
            </p>
          )}
          {/* Hairline progress; it parks where it stopped when paused. A recording on air has nothing to fill. */}
          {(active || status === "paused") && !(download.record && isLive(progress.stage)) && (
            <div className="relative mt-1.5 h-0.5 overflow-hidden rounded-full bg-border-strong">
              <motion.div
                // A stage with a count of its own starts the line over, rather than sliding it back.
                key={progress.stage}
                className={cn("h-full origin-left", status === "paused" ? "bg-subtle-foreground" : "bg-primary")}
                initial={false}
                animate={{ scaleX: progress.fraction }}
                transition={{ type: "spring", stiffness: 70, damping: 22 }}
              />
              {/* At work with nothing measured yet: a light runs along it, never a still line. */}
              {active && isBusy(progress.stage, progress.fraction) && (
                <div className="absolute inset-0 animate-shimmer bg-[linear-gradient(90deg,transparent_30%,var(--primary)_50%,transparent_70%)] bg-size-[200%_100%] motion-reduce:animate-none" />
              )}
            </div>
          )}
        </div>
      </Hint>

      <div className="flex shrink-0 items-start">
        {onAir && (
          <Action label="Stop and save the recording" onClick={() => stop(download.id)}>
            <Square />
          </Action>
        )}
        {active && !download.record && (
          <Action label="Pause" onClick={() => pause(download.id)}>
            <Pause />
          </Action>
        )}
        {status === "paused" && (
          <Action label="Resume" onClick={() => resume(download.id)}>
            <Play />
          </Action>
        )}
        {status === "failed" && <FailedAction download={download} />}
        {status === "finished" && download.path && !missing && (
          <>
            <Action label="Open" onClick={() => openDownloaded(download.path as string)}>
              <Play />
            </Action>
            <Action label="Show in folder" onClick={() => openDownloaded(download.path as string, "reveal")}>
              <FolderOpen />
            </Action>
          </>
        )}
        {missing && canDownloadAgain(download) && (
          <Action label="Download again" onClick={() => again(download.id)}>
            <ArrowDownToLine />
          </Action>
        )}
        {/* Neither on air (Stop keeps it) nor being finished: cancelling either would throw a recording away. */}
        {!onAir && !finishing && (
          <Action
            label={
              active
                ? download.record
                  ? "Stop waiting"
                  : "Cancel"
                : status === "paused"
                  ? download.record
                    ? "Remove from the list"
                    : isFileKey(download.url)
                      ? "Cancel"
                      : "Cancel and delete what was downloaded"
                  : "Remove from the list"
            }
            onClick={() => remove(download.id)}
          >
            {active || status === "paused" ? <X /> : <Trash2 />}
          </Action>
        )}
      </div>
    </div>
  );
}

/**
 * What a failed row offers: signing in where an account is the likely fix and
 * Siphon has none (signing in retries it by itself), the sign-in Siphon has
 * where the site's answer leaves it to the user, otherwise Try again; nothing
 * where trying again gives the same answer every time (too long for Share's
 * limit, protected by DRM, a file of its name already in a batch's folder):
 * its message says what to do instead.
 */
function FailedAction({ download }: { download: Download }) {
  const { retry } = useDownloads.getState();
  if (download.error?.kind === "too_long" || download.error?.kind === "drm" || download.error?.kind === "already_there") {
    return null;
  }
  const need = download.error?.sign_in;
  const likely = need && (need.chance === "needed" || need.chance === "maybe");
  if (need && likely && (!need.signed_in || (need.refused && need.chance === "needed"))) {
    return (
      <Action label={`Sign in to ${need.site}`} onClick={() => void signInSuggested(download.url, need.site)}>
        <LogIn />
      </Action>
    );
  }
  if (need?.signed_in && !need.refused) {
    return (
      <Action label={`Try with your ${need.site} sign-in`} onClick={() => retry(download.id, true)}>
        <LogIn />
      </Action>
    );
  }
  return (
    <Action label="Try again" onClick={() => retry(download.id)}>
      <RotateCw />
    </Action>
  );
}

/** The list's short names for the stages; downloading needs none, the percentage says it. */
const SHORT_STAGES: Record<Stage, string | null> = {
  queued: "Waiting",
  updating: "Updating engine",
  retrying: "Retrying soon",
  preparing: "Preparing",
  downloading_video: null,
  downloading_audio: null,
  downloading: null,
  merging: "Merging",
  converting: "Converting",
  subtitles: "Subtitles",
  chat: "Fetching chat",
  drawing_chat: "Drawing chat",
  finishing: "Finishing",
  waiting_live: "Waiting to go live",
  recording: null,
  reconnecting: "Stream paused",
  finalizing: "Finishing",
  copying_tracks: "Copying tracks",
  copying: "Copying",
};

const percent = (download: Download) => formatPercent(download.progress.fraction);

/** A recording's status line: REC and how long, how much, and how fast; or what it waits for. */
function recordingPieces(download: Download): ({ key: string; node: ReactNode } | "" | false | null | undefined)[] {
  const { progress } = download;
  const live = progress.live;
  if (progress.stage === "waiting_live") {
    const startsIn = live?.starts_at != null ? live.starts_at - Date.now() / 1000 : null;
    return [
      { key: "stage", node: "Waiting to go live" },
      startsIn != null && startsIn > 60 && { key: "starts", node: `starts in ${formatSpan(startsIn)}` },
    ];
  }
  return [
    {
      key: "rec",
      node:
        progress.stage === "reconnecting" ? (
          "Stream paused"
        ) : live?.stop_in != null ? (
          <span className="text-live">Catching up to Stop · {formatSpan(live.stop_in)}</span>
        ) : live?.behind != null ? (
          <span className="text-live">Catching up · {formatSpan(live.behind)} behind</span>
        ) : (
          <>
            <span aria-hidden className="size-1.5 animate-rec rounded-full bg-live motion-reduce:animate-none" />
            <span className="font-medium text-live">REC</span> {formatDuration(live?.elapsed ?? 0)}
          </>
        ),
    },
    live && { key: "size", node: formatBytes(live.bytes) },
    live?.disk_left != null && {
      key: "disk",
      node: (
        <span className="text-destructive">
          <HardDrive className="mr-0.5 inline align-[-1.5px]" />
          full in {formatSpan(live.disk_left)}
        </span>
      ),
    },
    progress.stage === "recording" && formatStreamSpeed(live?.bitrate) && { key: "rate", node: formatStreamSpeed(live?.bitrate) },
  ];
}

function MissingIcon({ missing, className }: { missing: Missing; className?: string }) {
  return missing.state === "unreachable" ? <Unplug className={className} /> : <FileX className={className} />;
}

/** A missing file's status, in a few words. */
function missingLabel(missing: Missing): string {
  if (missing.state === "gone") return "File missing";
  return missing.network ? "Network folder not reachable" : `Drive ${missing.place} not connected`;
}

/** Why a file is missing, and whether it can come back, for the row's hint. */
function whyMissing(missing: Missing, path: string | null): string {
  if (missing.state === "unreachable") {
    return missing.network
      ? `Siphon can't reach ${missing.place}. Once it can, the file is found again.`
      : `Drive ${missing.place} isn't connected. Connect it and the file is found again.`;
  }
  const folder = path?.slice(0, Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/")));
  return folder
    ? `It's no longer in ${folder}. It may have been moved or deleted.`
    : "It's no longer where Siphon saved it. It may have been moved or deleted.";
}

/** The status line's pieces, most important first: the ones at the end go first when the row is narrow. */
function statusPieces(download: Download, missing: Missing | null): { key: string; node: ReactNode }[] {
  const { status, progress, trim } = download;
  const clip = trim && {
    key: "clip",
    node: (
      <>
        <Scissors />
        {formatShortTimecode(trim.start)}–{formatShortTimecode(trim.end)}
      </>
    ),
  };
  if (missing) {
    const label = {
      key: "missing",
      node: (
        <>
          <MissingIcon missing={missing} />
          {missingLabel(missing)}
        </>
      ),
    };
    return clip ? [label, clip] : [label];
  }
  const pieces: ({ key: string; node: ReactNode } | "" | false | null | undefined)[] =
    status === "finished"
      ? [
          {
            key: "done",
            node: (
              <>
                <Check className="text-primary" />
                {download.size != null ? formatBytes(download.size) : "Done"}
              </>
            ),
          },
          download.recovered && { key: "recovered", node: "Recovered" },
          download.note && {
            key: "note",
            node: (
              <>
                <Info />
                {/* A recording's other note says the disk filled up and it stopped there. Rows
                    from before 0.13.1 have no flag, but their note says which it is. */}
                {download.noteLabel ??
                  ((download.asRecorded ?? download.note.includes("saved as it was recorded"))
                    ? "Saved as recorded"
                    : "Stopped early")}
              </>
            ),
          },
          clip,
        ]
      : status === "paused"
        ? [{ key: "paused", node: download.record ? "Stopped waiting" : `Paused ${Math.floor(progress.fraction * 100)}%` }, clip]
        : download.record && isLive(progress.stage)
          ? recordingPieces(download)
          : [
            {
              key: "stage",
              node: [SHORT_STAGES[progress.stage], percent(download)].filter(Boolean).join(" ") || "Downloading",
            },
            clip,
              progress.heading_for != null && { key: "heading", node: `≈ ${formatBytes(progress.heading_for)}` },
              formatEta(progress.eta) && { key: "eta", node: formatEta(progress.eta) },
              formatSpeed(progress.speed) && { key: "speed", node: formatSpeed(progress.speed) },
            ];
  return pieces.filter((piece): piece is { key: string; node: ReactNode } => Boolean(piece));
}

/** Everything the status line could say, in full, for the hint. */
function fullStatus(download: Download): string {
  const { status, progress, trim } = download;
  const clip = trim && `Clip ${formatTimecode(trim.start)} – ${formatTimecode(trim.end)}`;
  const live = progress.live;
  const parts =
    status === "finished"
      ? [
          download.recovered ? "Recovered recording" : "Done",
          download.size != null && formatBytes(download.size),
          clip,
          download.note,
        ]
      : status === "failed" || status === "left_out"
        ? [download.error?.message ?? (status === "failed" ? "Failed" : "Left out")]
        : status === "paused"
          ? [download.record ? "Stopped waiting for the stream" : "Paused", !download.record && percent(download), clip]
          : download.record && isLive(progress.stage)
            ? [
                STAGE_LABELS[progress.stage],
                live && progress.stage !== "waiting_live" && formatDuration(live.elapsed),
                live && progress.stage !== "waiting_live" && formatBytes(live.bytes),
                live?.stop_in != null && `catching up to Stop, ${formatSpan(live.stop_in)}`,
                live?.behind != null && `${formatSpan(live.behind)} behind live`,
                formatStreamSpeed(live?.bitrate),
                live?.disk_left != null && `the disk is full in ${formatSpan(live.disk_left)}`,
              ]
            : [
                STAGE_LABELS[progress.stage],
                percent(download),
                progress.heading_for != null && `heading for about ${formatBytes(progress.heading_for)}`,
                formatSpeed(progress.speed),
                formatEta(progress.eta),
                clip,
              ];
  return parts.filter(Boolean).join(" · ");

}

/** Whether a row's text left anything out: a clamped title or error, or a status piece that didn't fit. */
function isCutOff(text: HTMLElement | null): boolean {
  if (!text) return false;
  return [...text.querySelectorAll<HTMLElement>("p, p > span")].some(
    (element) => element.scrollHeight > element.clientHeight + 1 || element.scrollWidth > element.clientWidth + 1,
  );
}

function Action({ label, onClick, children }: { label: string; onClick: () => void; children: ReactNode }) {
  return (
    <Hint label={label}>
      <button
        type="button"
        aria-label={label}
        onClick={onClick}
        className="grid size-7 place-items-center rounded-md text-muted-foreground transition-colors hover:bg-border-strong hover:text-foreground [&_svg]:size-3.5"
      >
        {children}
      </button>
    </Hint>
  );
}
