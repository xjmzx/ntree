import { useEffect, useMemo, useRef, useState } from "react";
import { uniqueDirRels } from "./paths";
import {
  createMirrorTree,
  listDestFolders,
  orphanClips,
  orphanCompressed,
  trashCompressed,
  trashDestFiles,
  trashDestFolder,
  type DestFolder,
  type MirrorResult,
  type ScanRow,
} from "./tauri";
import type { MirrorState } from "../components/OperationOutput";

// Must match App's SAMPLE_SECS — the clip suffix is `.<secs>s.flac`.
const SAMPLE_SECS = 10;

type State =
  | { kind: "idle" }
  | { kind: "running" }
  | { kind: "done"; result: MirrorResult }
  | { kind: "err"; message: string };

type Status = { text: string; tone: "muted" | "warn" | "ok" | "alert" };

interface UseMirrorArgs {
  /** Rows the mirror covers (filtered library) — the source release set. */
  rows: ScanRow[];
  libRoot: string;
  /** Shared workspace destination (set in the Destination panel). */
  dest: string;
  /** The Compress panel's folder; its files whose clip is gone are orphans too. */
  compressDest: string;
  /** Source releases ("artist/release"); clip folders not in here are orphans. */
  sourceRels: Set<string>;
  /** The source folder is there. When it isn't (an unmounted drive) every clip
   *  would read as an orphan, so no orphan is reported at all. */
  sourceExists: boolean;
  onStatus: (s: Status) => void;
  /** Lifts mirror state to the shared OperationOutput strip. */
  onMirrorState?: (s: MirrorState) => void;
}

/**
 * All the "destination tree" logic that used to live inside WorkspacePanel,
 * decoupled from its UI so the controls (pkexec + create-mirror) can sit in
 * the Source & destination strip while the orphan list renders full-width
 * below it. Owns: the pkexec toggle, the create-mirror run + its lifted
 * state, the dest folder listing, and the derived orphan set.
 */
export function useMirror({
  rows,
  libRoot,
  dest,
  compressDest,
  sourceRels,
  sourceExists,
  onStatus,
  onMirrorState,
}: UseMirrorArgs) {
  const [sudo, setSudo] = useState(false);
  const [state, setState] = useState<State>({ kind: "idle" });
  const [folders, setFolders] = useState<DestFolder[]>([]);
  // File-grain orphans: clips whose SOURCE file is gone. The folder check below
  // is structurally blind to these — a track renamed inside a still-valid
  // release leaves a stale clip in a folder that is perfectly fine. Renaming 14
  // tracks in one release left 14 such clips, and the folder check could never
  // have seen one of them.
  const [orphanFiles, setOrphanFiles] = useState<string[]>([]);
  // Compressed copies whose clip is gone. Trashing a clip never reached the
  // compress tree, so these piled up (3,685 by 2026-11-13).
  const [orphanComp, setOrphanComp] = useState<string[]>([]);

  // The folders to create are the source folders themselves, path for path.
  // They used to be rebuilt from (artist, release) display pairs, which made a
  // literal "(no album)" folder for every loose-track artist and a tidied
  // duplicate of any folder whose name the tidying changed — each one empty,
  // each one then listed as an orphan, and each one re-made by the next run.
  const mirrorRels = useMemo(() => uniqueDirRels(rows, libRoot), [rows, libRoot]);

  // Mirror state up to the shared output strip.
  useEffect(() => {
    if (!onMirrorState) return;
    if (state.kind === "done") onMirrorState({ kind: "done", result: state.result });
    else if (state.kind === "err") onMirrorState({ kind: "err", error: state.message });
    else onMirrorState({ kind: state.kind });
  }, [state, onMirrorState]);

  // Each refresh gets a number; an answer that comes back after a newer
  // refresh started is dropped. Switching library source swaps the source and
  // its clip tree together, and a late listing of the OLD tree checked against
  // the NEW source would offer every one of its clips as an orphan.
  const generation = useRef(0);

  async function refreshFolders() {
    const gen = ++generation.current;
    const current = () => gen === generation.current;
    setFolders([]);
    setOrphanFiles([]);
    setOrphanComp([]);
    if (!dest.trim() || !sourceExists) return;
    orphanClips(dest, libRoot, SAMPLE_SECS)
      .then((v) => current() && setOrphanFiles(v))
      .catch(() => current() && setOrphanFiles([]));
    if (compressDest.trim()) {
      orphanCompressed(compressDest, dest)
        .then((v) => current() && setOrphanComp(v))
        .catch(() => current() && setOrphanComp([]));
    }
    try {
      const listed = await listDestFolders(dest);
      if (current()) setFolders(listed);
    } catch (e) {
      if (current()) onStatus({ text: `list folders failed: ${e}`, tone: "alert" });
    }
  }

  // Re-list whenever the destination changes — this is what surfaces orphans
  // (also re-run after a mirror-create or trash).
  useEffect(() => {
    refreshFolders();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dest, compressDest, libRoot, sourceExists]);

  // Orphans = clip folders with no matching source directory (renamed/removed
  // sources, stale leftovers). The Library tree shows in-source releases;
  // orphans are the residue it can't show.
  //
  // Compare the FULL relpath: the clip tree mirrors the source tree, so the
  // relpath is already the key. The old test truncated to the first two
  // segments, which silently mis-classified every category folder and every
  // multi-disc release as an orphan — and this list feeds a delete button.
  //
  // With no scan loaded, `sourceRels` is empty and EVERY clip folder would look
  // orphaned. That is not "all orphans", it is "we don't know" — and answering
  // it with a fully-armed prune button would offer to bin the entire clip tree.
  // Say nothing instead.
  const orphans = useMemo(
    () =>
      sourceRels.size === 0 || !sourceExists
        ? []
        : folders.filter((f) => !sourceRels.has(f.rel)),
    [folders, sourceRels, sourceExists],
  );

  async function createMirror() {
    const target = dest.trim();
    if (!target || mirrorRels.length === 0) return;
    setState({ kind: "running" });
    onStatus({
      text: sudo ? "mirroring… (pkexec — watch for prompt)" : "mirroring…",
      tone: "warn",
    });
    try {
      const result = await createMirrorTree(target, libRoot, mirrorRels, sudo);
      setState({ kind: "done", result });
      refreshFolders();
      // Detail (created / skipped / errors) lives in the OperationOutput strip;
      // the header chip stays a brief state word.
      onStatus({
        text: result.errors.length
          ? `mirror done · ${result.errors.length} errors`
          : "mirror done",
        tone: result.errors.length ? "warn" : "ok",
      });
    } catch (e) {
      setState({ kind: "err", message: String(e) });
      onStatus({ text: `mirror failed: ${e}`, tone: "alert" });
    }
  }

  async function trashFolder(f: DestFolder) {
    const n = f.audioCount;
    // Brief, fixed-size prompt — the folder name lives in the strip row, NOT
    // here. Embedding f.rel ballooned the native dialog for long titles (a
    // 200-char classical name filled the screen).
    if (
      !confirm(`Trash orphan? ${n} file${n === 1 ? "" : "s"} · recoverable.`)
    ) {
      return;
    }
    try {
      await trashDestFolder(dest, libRoot, f.path);
      onStatus({ text: "trashed", tone: "ok" });
      refreshFolders();
    } catch (e) {
      onStatus({ text: `trash failed: ${e}`, tone: "alert" });
    }
  }

  // Every orphan folder in one go, after one confirmation. After a large ndisc
  // reorganisation there can be a hundred or more, and trashing them one row
  // at a time is not a workflow. Each goes through the same per-folder command
  // (and its checks) as the row button; a failure is reported and the rest
  // carry on.
  async function trashOrphanFolders() {
    const list = orphans;
    const n = list.length;
    if (!n) return;
    const files = list.reduce((a, f) => a + f.audioCount, 0);
    if (
      !confirm(
        `Trash ${n} orphan folder${n === 1 ? "" : "s"} (${files} file${files === 1 ? "" : "s"})? ` +
          `They have no matching source release. Recoverable — goes to the OS trash.`,
      )
    ) {
      return;
    }
    let done = 0;
    const failed: string[] = [];
    for (const f of list) {
      try {
        await trashDestFolder(dest, libRoot, f.path);
        done += 1;
      } catch (e) {
        failed.push(`${f.rel}: ${e}`);
      }
    }
    onStatus(
      failed.length
        ? { text: `trashed ${done} of ${n} orphan folders · ${failed.length} failed: ${failed[0]}`, tone: "alert" }
        : { text: `trashed ${done} orphan folder${done === 1 ? "" : "s"}`, tone: "ok" },
    );
    refreshFolders();
  }

  async function trashOrphanCompressed() {
    const n = orphanComp.length;
    if (!n) return;
    if (
      !confirm(
        `Trash ${n} compressed file${n === 1 ? "" : "s"} whose clip is gone? ` +
          `Folders left empty are removed. Recoverable — goes to the OS trash.`,
      )
    ) {
      return;
    }
    try {
      const done = await trashCompressed(compressDest, libRoot, orphanComp);
      onStatus({ text: `trashed ${done} compressed file(s)`, tone: "ok" });
    } catch (e) {
      onStatus({ text: `trash failed: ${e}`, tone: "alert" });
    }
    refreshFolders();
  }

  async function trashOrphanFiles() {
    const n = orphanFiles.length;
    if (!n) return;
    if (
      !confirm(
        `Trash ${n} orphan clip${n === 1 ? "" : "s"}? Their source files no ` +
          `longer exist. Recoverable — goes to the OS trash.`,
      )
    ) {
      return;
    }
    try {
      const done = await trashDestFiles(dest, libRoot, orphanFiles);
      onStatus({ text: `trashed ${done} orphan clip(s)`, tone: "ok" });
      refreshFolders();
    } catch (e) {
      onStatus({ text: `trash failed: ${e}`, tone: "alert" });
    }
  }

  const running = state.kind === "running";
  const canRun = !!dest.trim() && mirrorRels.length > 0 && !running;

  return {
    sudo,
    setSudo,
    createMirror,
    running,
    canRun,
    mirrorRels,
    orphans,
    trashFolder,
    trashOrphanFolders,
    orphanFiles,
    trashOrphanFiles,
    orphanComp,
    trashOrphanCompressed,
  };
}

export type UseMirror = ReturnType<typeof useMirror>;
