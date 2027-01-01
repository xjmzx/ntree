import { useEffect, useMemo, useState } from "react";
import { usePersistedString } from "./usePersistedString";
import { librarySources, type LibrarySource, type ScanReport } from "./tauri";

// ---------------------------------------------------------------------------
// ntree's library "store" — the single home for the app's DB + config.
//
// "DB" here is the scan report (a JSON document persisted by the Rust side as
// last_scan.json; load/save live in lib/tauri). "Config" is the small set of
// persisted scalars that parameterise every read/scan/sample/publish path.
// Before this, all of it was declared inline in a 700+-line App component
// alongside the UI; pulling it here makes initialisation + data management one
// cohesive unit that App and the panels consume, instead of scattered useState.
//
// Scope (intentional, first pass): owns STATE + CONFIG + DERIVED selectors.
// The lifecycle (load-on-mount, scan, sample) stays in App for now because
// those flows also drive App's status UX; they can migrate here incrementally.
//
// ---------------------------------------------------------------------------
// UNIVERSALISING DB MANAGEMENT ACROSS THE ndisc SUITE (reference + spec)
//
// ndisc, nsmpl and ntree each carry a near-identical shape:
// a local "DB" + a handful of persisted path/config scalars + derived
// selectors over them. They will NOT share features 1:1, but they CAN share
// this *contract*. What a shared `@ndisc/library` (or copied spec) would need:
//
//  1. A DB abstraction with a uniform lifecycle: load() on mount, a current
//     snapshot in state, save() on mutation. ntree's DB is a JSON report;
//     ndisc/smpl use SQLite (rusqlite). So the shared piece is the *interface*
//     (load / snapshot / save / path), not the storage engine.
//  2. Config as a typed, namespaced, persisted key set. Today each app
//     hardcodes `afqc-tauri.*` / `smpl-tool.*` / `uk.upleb.ndisc` keys ad hoc.
//     Universalise: one `persistedConfig<Schema>(namespace)` helper so every
//     app declares its scalars once with a prefix.
//  3. The roots/terrain model as the shared path vocabulary — `(root, relpath)`
//     identity + the suite roots manifest (see ndisc schema/terrain-roots).
//     `libRoot`, `workspaceDest` etc. become named roots, not bare strings,
//     so the same DB rows resolve across machines/OSes.
//  4. Derived selectors (libRoot, relays, filtered/grouped views, sampled
//     signatures) as pure functions over (db, config) — shareable verbatim
//     once 1–3 align.
//  5. Identity/keychain as a separate, already-shared-by-convention layer
//     (lib/nostr per app); not part of the DB store, but co-initialised.
//
// Migration reality: the storage engines differ (JSON vs SQLite), so the win
// is a shared *interface + config-key + roots* spec with per-app adapters —
// this file is the working reference for the JSON-report variant.
// ---------------------------------------------------------------------------

const DEFAULT_ROOT = "/data/music";
const SCANNER_ROOT_KEY = "afqc-tauri.scanner.root";
const WORKSPACE_DEST_KEY = "afqc-tauri.workspace.dest";
const COMPRESS_DEST_KEY = "afqc-tauri.compress.dest";
/** The library source in use: "" for the main library, else a roots.json name. */
const SOURCE_KEY = "afqc-tauri.library.source";

const normPath = (p: string) => p.trim().replace(/\/+$/, "");
const PUBLISH_RELAY_KEY = "afqc-tauri.publish.relay";
// relay.nfunc.xyz is the suite's one relay. It used to be the locked secondary
// behind relay.fizx.uk (and nos.lol + primal before 0.4.1 — neither kept this
// key's events, checked 2026-10-02); fizx.uk was decommissioned and no longer
// resolves, so nfunc is now the publish relay and there is no secondary.
const DEFAULT_PUBLISH_RELAY = "wss://relay.nfunc.xyz";
// Locked extras joined after the publish relay. Empty for now; kept so the
// header chip / publish fan-out shape survives a future second relay.
const SECONDARY_RELAYS: string[] = [];
// Dead relays to strip from saved state. Every install before this one wrote
// relay.fizx.uk into PUBLISH_RELAY_KEY on first mount (usePersistedString
// persists its fallback), so without this they would keep publishing there.
const DEAD_RELAY_HOSTS = ["relay.fizx.uk"];

function isDeadRelay(url: string): boolean {
  const host = url
    .trim()
    .replace(/^wss?:\/\//i, "")
    .replace(/\/+$/, "")
    .toLowerCase();
  return DEAD_RELAY_HOSTS.includes(host);
}

/** One-shot, idempotent: rewrite a saved dead publish relay to the default
 *  before the persisted hook reads it. */
function migrateSavedPublishRelay(): void {
  try {
    const saved = localStorage.getItem(PUBLISH_RELAY_KEY);
    if (saved !== null && isDeadRelay(saved)) {
      localStorage.setItem(PUBLISH_RELAY_KEY, DEFAULT_PUBLISH_RELAY);
    }
  } catch {
    // storage unavailable — nothing saved to migrate
  }
}
migrateSavedPublishRelay();

export interface Library {
  /** The "DB": the current scan report (null until loaded/scanned). */
  report: ScanReport | null;
  setReport: (r: ScanReport | null) => void;
  /** Scanner source root (persisted). */
  root: string;
  setRoot: (v: string) => void;
  /** Shared mirror/sample destination (persisted). */
  workspaceDest: string;
  setWorkspaceDest: (v: string) => void;
  /** Web-optimised (AAC) compress destination (persisted). */
  compressDest: string;
  setCompressDest: (v: string) => void;
  /** Editable first relay (persisted); joined with the locked secondaries. */
  publishRelay: string;
  /** Effective relay list used across reads/publish (publish relay first). */
  relays: string[];
  /** The library root the rows are relative to: the report's root if loaded,
   *  else the configured scanner root. */
  libRoot: string;
  defaultPublishRelay: string;
  /** Extra library folders from the suite's roots.json (not the main one). */
  extraSources: LibrarySource[];
  /** Every library folder, the main one first. The video page covers them all,
   *  whichever one is in use. */
  allRoots: { name: string; path: string }[];
  /** The main library's folder, whichever one is in use. */
  mainRoot: string;
  /** For a heading: "" for the main library, " (Mixes)" for an extra one. It
   *  goes by the collection ndisc files it into, else its roots.json name. */
  titleSuffix: string;
  /** The extra source in use, or null for the main library. */
  activeSource: LibrarySource | null;
  /** "" for the main library, else an extra source's name. */
  setSourceName: (name: string) => void;
  /** Its name for load/save of the saved scan; null = the main library. */
  reportSource: string | null;
  /** roots.json has been read: until then, which library is in use is unknown. */
  sourcesReady: boolean;
  /** The source folder is there. False (an unmounted drive): no orphan checks. */
  sourceExists: boolean;
}

export function useLibrary(): Library {
  const [rawReport, setReport] = useState<ScanReport | null>(null);
  const [mainRoot, setMainRoot] = usePersistedString(SCANNER_ROOT_KEY, DEFAULT_ROOT);
  const [mainDest, setMainDest] = usePersistedString(WORKSPACE_DEST_KEY, "");
  const [mainCompress, setMainCompress] = usePersistedString(COMPRESS_DEST_KEY, "");

  // Library sources (ndisc docs/library-roots-design-2026-12-08). The main
  // library is the scanner folder ntree always had, with its own clip and
  // compress folders. An extra source from roots.json brings its own clip tree
  // and its own saved scan, and switching swaps all of them at once, so a scan,
  // a clip or an orphan check never pairs one library with another's tree.
  const [sources, setSources] = useState<LibrarySource[]>([]);
  const [sourcesReady, setSourcesReady] = useState(false);
  const [sourceName, setSourceName] = usePersistedString(SOURCE_KEY, "");
  // Re-read on every switch, so a drive mounted since launch reads as there.
  useEffect(() => {
    librarySources()
      .then(setSources)
      .catch(() => setSources([]))
      .finally(() => setSourcesReady(true));
  }, [sourceName]);
  const extraSources = useMemo(
    () => sources.filter((s) => normPath(s.path) !== normPath(mainRoot)),
    [sources, mainRoot],
  );
  const allRoots = useMemo(
    () => [
      { name: "library", path: normPath(mainRoot) },
      ...extraSources.map((s) => ({ name: s.name, path: normPath(s.path) })),
    ],
    [mainRoot, extraSources],
  );
  const activeSource = sourceName
    ? (extraSources.find((s) => s.name === sourceName) ?? null)
    : null;

  const root = activeSource ? activeSource.path : mainRoot;
  const workspaceDest = activeSource ? (activeSource.clips ?? "") : mainDest;
  const compressDest = activeSource ? (activeSource.compress ?? "") : mainCompress;
  // An extra source's folders come from roots.json and are not edited here.
  // A scan reports its root back through setRoot; for an extra source that is
  // its own path, which must not overwrite the main library's.
  const setRoot = (v: string) => {
    if (activeSource) {
      if (normPath(v) === normPath(activeSource.path)) return;
      setSourceName("");
    }
    setMainRoot(v);
  };
  const setWorkspaceDest = (v: string) => {
    if (!activeSource) setMainDest(v);
  };
  const setCompressDest = (v: string) => {
    if (!activeSource) setMainCompress(v);
  };
  // A report belongs to the library it was scanned from. One for another
  // root (mid-switch, before the right one has loaded) is not shown: pairing
  // it with this library's clip tree is exactly how every clip reads as an
  // orphan.
  const report =
    rawReport && normPath(rawReport.root) === normPath(root) ? rawReport : null;
  const mainSource = sources.find((s) => normPath(s.path) === normPath(mainRoot));
  const sourceExists = activeSource ? activeSource.exists : (mainSource?.exists ?? true);
  const [publishRelay] = usePersistedString(
    PUBLISH_RELAY_KEY,
    DEFAULT_PUBLISH_RELAY,
  );
  const relays = useMemo(
    () => {
      const saved = publishRelay.trim();
      const primary =
        saved && !isDeadRelay(saved) ? saved : DEFAULT_PUBLISH_RELAY;
      // A publish relay set to the mirror itself must not be listed twice.
      return [primary, ...SECONDARY_RELAYS.filter((r) => r !== primary)];
    },
    [publishRelay],
  );
  const libRoot = report?.root ?? root;

  return {
    report,
    setReport,
    root,
    setRoot,
    workspaceDest,
    setWorkspaceDest,
    compressDest,
    setCompressDest,
    publishRelay,
    relays,
    libRoot,
    defaultPublishRelay: DEFAULT_PUBLISH_RELAY,
    extraSources,
    allRoots,
    mainRoot,
    titleSuffix: activeSource
      ? ` (${activeSource.collection ?? activeSource.name})`
      : "",
    activeSource,
    setSourceName,
    reportSource: activeSource ? activeSource.name : null,
    sourcesReady,
    sourceExists,
  };
}
