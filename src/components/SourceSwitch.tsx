import { cn } from "../lib/cn";
import type { LibrarySource } from "../lib/tauri";

interface SourceSwitchProps {
  /** The main library's folder. */
  mainPath: string;
  extraSources: LibrarySource[];
  activeSource: LibrarySource | null;
  /** "" for the main library, else an extra source's name. */
  onPick: (name: string) => void;
  disabled?: boolean;
}

/** Which library is in use: the main one, or an extra source from the suite's
 *  roots.json. Each has its own clip folder and saved scan; switching swaps all
 *  three. Draws nothing when there is only the main library. */
export function SourceSwitch({
  mainPath,
  extraSources,
  activeSource,
  onPick,
  disabled,
}: SourceSwitchProps) {
  if (extraSources.length === 0) return null;
  return (
    <span className="flex items-center gap-1 normal-case tracking-normal font-normal">
      {[null, ...extraSources].map((s) => {
        const on = s ? activeSource?.name === s.name : !activeSource;
        return (
          <button
            key={s?.name ?? ""}
            type="button"
            disabled={disabled}
            aria-pressed={on}
            onClick={() => onPick(s?.name ?? "")}
            title={
              s
                ? `${s.path}` +
                  (s.clips ? ` → clips in ${s.clips}` : " — no clip folder in roots.json") +
                  (s.exists ? "" : " · not found (a drive not mounted?)")
                : `${mainPath} — the main library`
            }
            className={cn(
              "px-1.5 py-0.5 rounded text-[10px] transition-colors disabled:opacity-50",
              on ? "bg-accent text-bg" : "bg-surface text-muted hover:text-fg",
              s && !s.exists && "text-warn",
            )}
          >
            {s ? s.name : "library"}
          </button>
        );
      })}
    </span>
  );
}
