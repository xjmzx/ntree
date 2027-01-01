# Changelog

All notable changes to **ntree** (formerly `audio-flac-quality-check-tauri`,
then `ndisc.blobtree`, `ndisc.tree` and `ndisc-tree`).

ntree publishes **NIP-94 (kind:1063)** clip metadata and reads **kind:7**
reactions, but it is *not* a participant in ndisc's `release.vN` wire contract —
it describes clips, not releases. So it tracks a single axis: this app's own
semver, below. Shared contracts it *consumes* are named per entry (currently
ndisc's `published.json` manifest, and `~/.config/ndisc-suite/roots.json`).

> **Note on the entries below.** This file was started at **0.3.0** (2026-07-14).
> Everything from **0.2.12** down is **reconstructed from git history and the tag
> ranges** — the `Cut 0.2.x` commits carry good bodies, so the substance is
> accurate, but these are summaries written after the fact rather than notes
> taken at the time. Treat the git log as canonical if they ever disagree.
> The **0.2.7** entry covers a six-week, 37-commit stretch that was tagged only
> at the end of it.

## 0.6.1 — 2027-01-01

### Changed

- **The Library and Library quality stats headings name the library in use**,
  such as *Library (Mixes)*. Both always followed the switch under *Source*, but
  nothing said so. The quality page now has that switch too.

## 0.6.0 — 2027-01-01

### Changed

- **The video page covers every library folder.** It only showed the library in
  use on the home page, so videos in `music_mixes` were missing with nothing to
  say so. It now lists the main library and every `type: "source"` folder in
  `roots.json`, says how many videos each has, and names a folder that isn't
  there. Videos that need work come first.

### Fixed

- **A converted video's original can't replace an earlier one in the backup
  folder.** All libraries share that folder, so a name already taken there now
  gets a number. The backup folder must be outside every library folder.

## 0.5.0 — 2026-12-09

### Added — more than one library folder

- **A switch between library sources**, beside *Source*. The main library is
  the scanner folder ntree always had. Each `type: "source"` folder in the
  suite's `~/.config/ndisc-suite/roots.json` (such as `music_mixes`) is
  offered too, with the clip folder that mirrors it (`type: "output"`,
  `mirrorOf` its name). Switching swaps the source folder, the clip folder and
  the saved scan together; a roots.json folder isn't edited in ntree.
- **Each source keeps its own saved scan.** The main library stays in
  `last_scan.json`; another source gets `last_scan.<name>.json`. Scanning the
  mixes no longer replaces the music scan.
- **Clips of a locked release can't be published.** ndisc's `catalogue.json`
  (version 2) marks releases in a locked collection, and ntree refuses before
  uploading and again where the event is signed. A folder ndisc hasn't
  catalogued yet, under a root that ndisc files into a collection, is held
  back the same way, and so is everything under such a root when the
  catalogue is from an older ndisc. The Publish panel says why.

### Fixed

- **Orphan checks never pair one library with another's clips.** A listing
  that arrives after a switch is dropped, a scan for another folder isn't
  shown, and nothing is reported as an orphan when the source folder isn't
  there (an unmounted drive).

## 0.4.9 — 2026-12-08

### Added — Windows builds

- The release now carries a **Windows x86_64 NSIS installer** alongside the
  Linux `.deb` and the macOS `.dmg` — the same job ndisc, nping and nplay run.
  This settles the "Windows builds — under consideration" note under 0.3.x.
- ntree compiles on Windows: `mirror_tree_privileged` is `#[cfg(unix)]`, and on
  Windows it returns an error pointing at the plain mirror into a folder you
  own. Copying ownership as an NTFS ACL is still an open design decision, not
  taken here. Linux and macOS are unchanged.
- No console window per ffprobe/ffmpeg run on Windows: `tool_cmd` (scan,
  measure, sample) now goes through `tools::quiet_command`, so a library scan no
  longer opens one window per track.
- ffmpeg and ffprobe are found on `PATH` only there (`winget install ffmpeg`).
  Scan, sample, publish and the plain mirror were checked on Windows 11.

### Fixed — clip cutting at some offsets

- Cutting a clip failed with "Conversion failed!" whenever ffmpeg's accurate
  seek left a first block under FLAC's 16-sample minimum — e.g. 30s into a
  44.1kHz file with 4096-sample blocks, one of the commonest encodings. Clips
  now start on the source's own frame boundary (`-noaccurate_seek`), up to one
  block (~93ms) early.
- ffmpeg failures report the line that actually names the problem, not the
  generic trailer at the bottom of stderr.

### Added — which ffmpeg ran

- The sampling failure panel names the ffmpeg in use, with version and path
  (e.g. `ffmpeg 9.1 (/opt/homebrew/bin/ffmpeg)`), read once at startup.
  `tools.rs` stays byte-identical across ntree, nplay and nsmpl.

## 0.4.8 — 2026-11-24

### Added — update check on the version chip

The version chip now checks GitHub once a day for a newer published release
(`/releases/latest`, so pre-release tags never count). When one exists, a dot
appears on the chip's corner; clicking the chip opens a popover with the status,
a link to the release page, **Check now**, and a **Check daily** switch to turn
it off. Notify-only: nothing is downloaded or installed. Shared with ndisc —
`src/lib/updateCheck.ts` and `src/components/VersionChip.tsx` are vendored, only
`APP_REPO` differs.

### Changed — new icon

New icon master from the suite's icon set; the Linux raster sizes are
regenerated from it (`make icons`).

## 0.4.7 — 2026-11-13

### Changed
- **New icon**: the n in a split circle.
- **Header quality bar** is twice as tall (easier to hover), and the lossless / lossy / uncertain percentages sit under it, as on the Library Quality page, with the track count. The bar and the page share one list of verdicts, colours and order, so each headline figure is one continuous span of the bar.
- **Verdict colours**: no red in the bar. Probably lossy is lilac; Lossy (a lossy codec, e.g. MP3) is a calm teal, since it is a large, expected share of a real library. The headline "lossy" figure takes the colour of its larger part.
- **Library**: release rows sit on the Library's own background, lifting only on hover, instead of a fixed blue that clashed with every theme; an artist row is one even band (its status block shares the name's fill).

## 0.4.6 — 2026-11-13

### Added
- **Orphan compressed files.** The orphan strip now also lists compressed clips whose clip is gone (trashed, or renamed with its source), with its own **Trash all**: to the OS trash, recoverable, and the folders it leaves empty are removed. Until now the clip-side Trash buttons never reached the compress folder, so every removed clip left its compressed copy behind. The check stays silent rather than guess when there are no clips to compare against or the two folders overlap.

## 0.4.5 — 2026-11-13

### Added
- **Trash all for orphan folders.** Clip folders with no matching source release can be trashed in one go, after one confirmation, instead of row by row. Each goes through the same command as the row button, to the OS trash (recoverable); a failure is reported and the rest carry on.

### Changed
- The orphan-folder list and the "scan report no longer matches disk" paths open folded, behind **Show list** / **Show N paths**, so a launch after a big library change no longer fills the window.
- The Library keeps a minimum height; when the notices above it need more room, the page scrolls instead of the Library collapsing under the footer.

## 0.4.4 — 2026-11-05

### Changed — relay.fizx.uk is gone: relay.nfunc.xyz is the only relay

The fizx.uk server was decommissioned and `relay.fizx.uk` no longer resolves, so
every path that used it was dead. **`wss://relay.nfunc.xyz`** — the same
nostr-rs-relay build, already holding the catalogue — is now the publish relay,
the feed relay, the reaction relay (read and write) and the header-profile relay.
There is no locked secondary any more, so a clip is published once, not twice
to the same relay.

Installs that saved `relay.fizx.uk` as the publish relay (every earlier install
did, on first launch) are rewritten to `relay.nfunc.xyz` once, on load.

## 0.4.3 — 2026-10-06

### Fixed — "create mirror" made its own orphans

The mirror step built each clip folder's name from the artist / release labels
the library view displays, and tidied it. So it created:

- a literal folder called **`(no album)`** for every artist whose tracks sit
  directly in the artist folder, and
- a **tidied duplicate** of any folder whose real name the tidying changed — a
  leading space, leading dots, a trailing dot.

Each was empty, matched no source folder, was correctly reported as an orphan —
and was made again by the next mirror run, so trashing them never stuck.

The mirror step now creates each folder from the source folder's real path,
character for character. In place of the tidying there is a guard on the path's
shape: nothing absolute and nothing containing `..`, so a folder can only be
created inside the destination. After upgrading, trash the orphans once more;
they will not come back.

No clip was ever lost to this — the sampler has always created the correctly
named folder for a clip itself.


### Fixed — short tracks get a real clip

Every clip was cut starting 30 seconds in, whatever the track's length. A track
shorter than that produced a file with no audio in it — which then counted as
sampled for good — and a 31-second track produced a one-second clip.

- **The clip window slides back to fit.** A track too short for the usual
  position gets a full clip ending at its end; a track shorter than a clip is
  taken whole. The timeline and the details panel draw the clip where it is.
- **An empty clip is not a sampled track.** ntree reads the sample count in each
  clip's FLAC header: a clip that holds no audio shows as unsampled and is cut
  again. If a cut still produces nothing, the sampler retries from the start and
  reports a failure rather than leave an empty file behind.
- **The same for web copies.** An empty `.m4a` counts as not compressed, and
  Compress refuses to encode a clip with no audio.

After upgrading, run Sample and then Compress: the clips that were empty are
offered again. A clip that is merely short (from a 30–40 second track) is a
valid clip and is kept; delete it to have it re-cut at full length.

### Added — Compress shows its progress

A Compress run now draws the same progress strip as a scan or a sample: count,
current clip, percentage, bar. Its progress was already being tracked and was
never drawn — a run over a whole library showed a stop button and nothing else.


### Changed — clips and reactions go to our own relays only

ntree was the last but one app still publishing to `nos.lol` and
`relay.primal.net`. Neither kept this key's events, and ndisc, nplay, nview and
ntune had already moved to the suite's own pair.

- **Clips:** the locked secondary relay is now `relay.nfunc.xyz` (the hub's
  mirror) in place of `nos.lol` + `relay.primal.net`. The first relay is still
  the editable publish relay, `relay.fizx.uk` by default.
- **Reactions** are sent to and read from `relay.fizx.uk` + `relay.nfunc.xyz`.

Both are whitelist-only relays: a key that is not allowed on them publishes
nowhere. Nothing already published moves or is deleted.

## 0.4.0 — 2026-10-06

### Changed — the web copy of a clip is AAC, not Opus

The Compress step writes each clip's web-optimised copy as **AAC in an MP4
container** (`track.10s.m4a`) instead of Opus (`track.10s.opus`). Opus is the
better codec per bit; a discovery clip is worth as much as the number of places
it plays, and AAC plays everywhere — every browser, and Apple's devices in
particular. Reach over efficiency.

- **128 kbps, stereo, 44.1 kHz**, AAC-LC, index at the front of the file
  (`+faststart`) so a browser can start before the whole clip has arrived. Every
  clip is written at 44.1 kHz — Opus resampled on its own, AAC does not, and a
  96 or 192 kHz AAC file is what a phone declines to play.
- ffmpeg's own `aac` encoder, so Linux, macOS and Windows produce the same thing.
- A clip comes to about 170 KB, against about 210 KB for the Opus one.

**Existing `.opus` files are not touched and no longer count.** After upgrading,
every clip reads as "not compressed": run Compress to make the `.m4a` set, then
delete the old `.opus` files yourself. Nothing published is affected — ntree
publishes the FLAC clip.

**Pairs with nsmpl 0.6.0**, which finds a clip's web copy by its name; upgrade
both together.

## 0.3.5 — 2026-09-30

### Fixed

- **macOS now actually stores the signing key.** The macOS build had no
  keychain backend compiled in, so the keyring library fell back to an
  in-memory placeholder: it accepted a key, reported success and kept nothing,
  not even until the next command. Every platform now names its backend
  explicitly (Keychain on macOS, Secret Service on Linux, Credential Manager
  on Windows), the UI reports the backend the build really has instead of
  saying "libsecret" everywhere, and saving a key reads it back to confirm.
  Linux and Windows builds are unchanged.

### Changed

- **Linux releases ship a `.deb` only.** The AppImage bundled its own
  webkit2gtk (~80 MB against the `.deb`'s ~6 MB) for distros nobody here runs,
  and needs libfuse2 on current Ubuntu. Other distros can build from source.
  Earlier releases keep theirs.
- **New icon**, from the 2026-09-29 Figma export.

## 0.3.3 — 2026-09-22

### Fixed — search missed names the filesystem holds decomposed

Filenames arrive in whichever Unicode normalisation the filesystem holds, and
the search filters compared raw strings. A name stored NFD — this library has
one, `02 Wöden's Phallus.flac`, with `o` + U+0308 — is a different string from
the NFC form a keyboard produces, though the two render identically. Typing
`Wöden` matched nothing; `den` matched.

- The path index in `App.tsx` is now built with `searchKey` (NFC + lowercase)
  rather than `toLowerCase`, keeping the precompute-once optimisation that
  keeps the ~18k-row filter cheap per keystroke.
- The table filter and the feed filter fold both sides at comparison time
  (`src/lib/search.ts`), so it also works for values ingested earlier.

**Stored paths are never normalised.** A filename on Linux is a byte string
with no canonical equivalence at the filesystem layer; rewriting one to NFC
yields a path that does not exist. Comparison-time only. Reasoning in ndisc's
`schema/identity-normalisation-design-2026-09-22.md`.

## Unreleased

### Changed — named ntree everywhere it is shown

- The binary, product name, window title, macOS bundle (`ntree.app`), Linux
  desktop entry and icon, and the release files built from them are now
  **ntree**, matching the repo. They were `ndisc-tree` (window title
  `ndisc.tree`).
- **Kept on purpose:** the bundle identifier `uk.fizx.audioflacqualitycheck`,
  the keychain service `audio-flac-quality-check-tauri`, and the localStorage
  keys. They locate the saved scan report, the nsec and the settings; renaming
  them would orphan all three.
- `make install` and `install.sh` remove the old `ndisc-tree` install when they
  put the new one down.

### Fixed — the last two Linux-only runtime paths

- **`open_folder` shelled out to `xdg-open`**, which is Linux's name for that
  verb and exists nowhere else, so the double-click "open containing folder"
  action failed on macOS while looking like an app bug. Now goes through
  `tauri-plugin-opener`, already a dependency and already registered, which
  picks the right verb per platform.
- **The sudo mirror-tree path shelled out to `pkexec`.** macOS has no pkexec;
  its equivalent is AppleScript's `do shell script … with administrator
  privileges`, which raises the native authorisation panel. Split behind
  `cfg(target_os)` into a `run_privileged` helper, so Linux keeps polkit
  unchanged and macOS gets its own prompt. `mirror_tree_pkexec` is renamed
  `mirror_tree_privileged` — it no longer names a Linux binary.
- The macOS arm adds AppleScript escaping *on top of* the shell quoting the
  paths already carry, in that order (backslashes before quotes; the reverse
  corrupts the path). Album directories contain apostrophes, and `shell_quote`
  renders those with backslashes, so this is load-bearing. Covered by unit
  tests and verified end to end against real `osascript` with names containing
  apostrophes, double quotes and backslashes.

**Not verified:** the authorisation panel itself, which needs an interactive
password. The escaping and the code paths are tested; the prompt is not.

### Windows — vendored `tools.rs` only

- The shared `tools.rs` gained a `quiet_command()` that sets `CREATE_NO_WINDOW`,
  so spawning ffmpeg/ffprobe/aubio no longer gives each child its own console
  window on Windows. Carried here to keep the file byte-identical across nplay,
  nsmpl and ntree, as its own header requires.
- **Inert in this app for now, and unverified.** ntree still does not build on
  Windows — `mirror_tree_privileged` uses `std::os::unix::fs::MetadataExt`
  unconditionally (`uid`/`gid`/`mode`), which is four compile errors in one
  function. ntree's own spawn sites also still go through `tool_cmd()`, which
  was left alone; they want the same flag once the app compiles there.

### Windows builds — under consideration, not offered

- The suite's release workflow can build a **Windows x86_64 NSIS installer**, and
  ndisc, nping, nplay and nchat now do. **ntree deliberately does not yet**, and
  for a harder reason than the others: it does not compile on Windows at all.
- `mirror_tree_privileged` uses `std::os::unix::fs::MetadataExt` unconditionally
  (`uid`/`gid`/`mode`) — four errors in one function. Making it compile is small;
  making it *work* is not. Underneath sits `run_privileged`, whose non-macOS arm
  shells out to `pkexec sh -c` with a POSIX script (`chown -R`, `chmod -R`).
  Windows has none of that, and the NTFS equivalent of POSIX ownership is an ACL
  — a different model, not a different syntax. That is a design decision to take
  before any installer is worth producing.

## 0.3.2 — 2026-09-02

### macOS builds

- The release workflow now builds a **macOS arm64 `.dmg`** alongside the Linux
  `.deb`/`.AppImage`. The macOS job runs after the Linux one and only
  appends its asset, so the Linux job stays the single owner of the release
  name and notes.
- Unsigned and un-notarised, like the rest of the suite. Gatekeeper blocks the
  first launch until the app is opened from the context menu, or cleared with
  `xattr -dr com.apple.quarantine /Applications/ndisc-tree.app`.
- **This dmg is untested.** It is known to build; it is not known to run. No
  macOS build of this app has been launched.
- Two paths remain **Linux-only at runtime**: `open_folder` shells out to
  `xdg-open`, and the sudo mirror-tree path to `pkexec`. Both compile on macOS
  and both fail when called.

### Fixed

- **External tools were invisible to an installed macOS `.app`.** ffmpeg and ffprobe were
  spawned by bare name, which searches the process PATH — and an app launched
  from Finder, Spotlight or the Dock inherits launchd's PATH, not a shell's, so
  Homebrew's `/opt/homebrew/bin` is not on it. `brew install ffmpeg` followed by
  the app insisting it was "not found on PATH" was the symptom. A new vendored
  `src-tauri/src/tools.rs` resolves each tool to an absolute path
  (`NDISC_TOOL_<NAME>` override, then PATH, then the well-known directories),
  and the not-found message now names the package rather than the binary, says
  where it looked, and gives the override to set. Only successful lookups are
  cached, so installing a missing tool takes effect without a restart. Linux is
  unaffected — ffmpeg lands in `/usr/bin`, which is on every PATH — which is why
  this went unseen in apps developed there.
- Batch operations now check for the tools they need **before** they start.
  A missing ffmpeg previously meant the scan walked the entire library and
  marked every single file Failed — accurate, and silent about the cause. The
  five batch entry points fail immediately with a message naming the fix.
- `workflow_dispatch` checked out the default branch while publishing to the
  tag it was handed, so a manual run uploaded main-built artifacts to an older
  tag's release. Checkout now pins `ref` to the tag being released. Tag pushes
  were never affected.

## 0.3.1 — 2026-07-27

### Multi-disc folder collapse (display)
- Sibling disc folders (`…/Album/CD1`, `…/Album/CD2`) now collapse into a single
  album node in the library tree, matching nsmpl/nplay. The collapse lives only in
  the display grouping (`collapseDiscAlbum` in `group()`): `splitPath` and the raw
  per-track `_album` are left untouched, so the mirror/sample/publish paths stay
  per-disc (no orphaning). Tracks order by disc then filename. `isDiscDirName`
  vendored, kept in step with the suite.

### Suite top-bar grammar + version chip
- The version chip shows only `major.minor.patch` (suffix → tooltip,
  `shortVersion`), replacing the old status-folding chip; the density selector
  moves into the left identity zone as a bare Segmented (shared placement with
  nsmpl); mauve active state; the right-zone toolbar ordered to the suite grammar.

### Hi-res verification
- The spectral test catches lossy pretending to be lossless. This catches the
  other lie: a file **claiming** a high sample rate that was upsampled from a
  44.1/48 kHz source — bigger on disk with no more music in it. Real >48 kHz
  material carries content above CD's 22.05 kHz ceiling; an upsample is
  brick-walled there and reads as digital silence.
- New badge beside the sample rate: **`HR`** genuine · **`UP`** upscaled ·
  **`HR?`** inconclusive. Orthogonal to `verdict` — a file can be honestly
  LOSSLESS *and* an upscaled fake, which the plain test would wave through.
- Costs one extra ffmpeg pass, run **only** for files claiming > 48 kHz, so the
  rest of the scan is unchanged. Thresholds calibrated against a real library
  (genuine hi-res measured −18 to −37 dB above the cutoff), with a wide band
  between −50 and −70 dB.

### Clip-coverage bars in the Library
- The scan now records each track's **duration** — added to the existing
  ffprobe call (`format=duration`, a header read, no extra cost). Reports
  written by older builds load unchanged and simply show no bar until the next
  re-scan.
- Every audio track row gains a **clip-coverage bar**: the fixed 10 s clip as a
  fraction of the full source-track duration, on a perceptual (sqrt) scale so
  the common 3–4 % range stays visible (tracks ≤ 10 s read as fully sampled).
  Album and artist rows carry a duration-weighted **rollup**. No `%` labels —
  the true durations ride in the tooltip.

*Forward note:* the bar assumes the constant 10 s clip (`SAMPLE_SECS`). When
variable-length sampling lands, per-track clip length should be read from the
actual `.<secs>s.flac` clip rather than the constant — `nsmpl` already probes
per-clip length this way.

### Web-optimized Opus compress step
- A separate step alongside Sample (own destination, own cancel flag):
  re-encode the FLAC clips under the workspace dest to **Opus** under a new
  *compress* dest, mirroring the tree. `ffmpeg -vn -ac 2 -c:a libopus -b:a 96k`
  — the **`-ac 2` stereo downmix** is deliberate: web discovery clips want
  stereo, and it sidesteps libopus rejecting multichannel sources (a 5.1 FLAC
  clip failed with *"Invalid channel layout 5.1(side)"* until the downmix).
  Idempotent (existing `.opus` skipped), with the same rayon batch / progress /
  cancel machinery as sampling, a coverage scan, and an inline error panel.
- New third column in the top strip: **Source · Destination · Compress**.
  Shrinks a real clip set roughly **28 GB → ~150 MB** (18,795 clips), the
  artifact a web reader should serve instead of the archival FLAC.

*Forward note:* the clip.v1 NIP-96 uploader should publish the **Opus** file
rather than the FLAC — that rides the clip.v1 producer wave, not this change.

### Monochrome dot model — library indicators
- 0.3.0 greyed the *chrome*; this greys the **library indicators** to match,
  via a new **`--c-medium`** token — green in the colour themes, off-white grey
  in mono, mirroring ndisc's reference. Leaf-dots, the track/release count
  glyphs, the clip-coverage / sample-segment bars, the scope status dot, and the
  sample-detail markers all move onto it, so mono reads monochrome.
- The **HI-RES / LOSSLESS quality verdicts stay green** — a verdict is
  information, never decoration, so it keeps its colour in every theme (the same
  reason ndisc never greys `--c-ok`).

### Theme-button tooltip is now 3-state
- The title cycles fizx → upleb → mono (0.3.0), but its tooltip was still
  2-state — it mislabelled the `upleb` and `mono` states, and `mono` is the
  default, so a fresh install greeted you with the wrong label. It now names all
  three states correctly.

### Shared suite dir resolved per platform
- `published.json` / `catalogue.json` / `bpm.json` and the `roots.json` config
  now resolve through `suite_shared_dir()` / `suite_config_dir()` per platform
  (Linux + macOS `$HOME/.local/share/ndisc-suite`; Windows
  `%LOCALAPPDATA%\ndisc-suite`) instead of a hardcoded Linux path. Part of the
  suite-wide wave so a Windows build can read ndisc's exported manifest at all —
  the old path fails outright on Windows, where `HOME` is normally unset.

### Density toggle + library consistency with nsmpl
- New **super / slim / wide** density control in the header (the same `Segmented`
  pattern nsmpl uses), scaling the Library tree's artist/album/track row padding —
  compact for large scans, roomy for browsing. Persisted; defaults to `slim` (the
  prior sizing).
- Softened the **artist-row weight** (`font-semibold` → `font-medium`) to match
  ndisc's lighter row treatment — part of aligning ntree's Library with nsmpl's
  and ndisc's (the shared `--c-medium` dot model, count glyphs, and now density).

## 0.3.0 — 2026-07-14

### Monochrome theme — and it is now the default
- **New `mono` theme**; the title cycles **fizx → upleb → mono**. Monochrome is
  the **default**: no stored choice, an unrecognised one, or no localStorage at
  all resolves to `mono`. An existing choice is respected, so only a fresh
  install lands there.
- **Chrome goes greyscale; MEANING keeps its colour.** `.theme-mono` declares
  *only* the greyscale tokens — anything it does not redeclare keeps its `:root`
  value, so `ok` / `warn` / `alert` / `lossy` / `nostr` stay coloured with no
  work. **The block is a list of what does not mean anything.**
- Brand tokens were each doing two jobs, but hue was never their *only* carrier —
  hierarchy also lives in indent, fill, icons and labels — so it moves onto
  **luminance**: `mauve` (upper tier) sits brighter than `digital` (lower tier).
- **Fixes a theme flash on every launch.** The class was applied in a `useEffect`,
  which runs *after* the first paint. Now set pre-render by an inline script in
  `index.html`.

### Two brand tokens were carrying DATA — split before the theme could exist
- **`--c-lossy`.** `mauve` was the **LOSSY verdict** colour. Greyscale the brand
  and LOSSY becomes indistinguishable from **UNKNOWN** (`muted`). A verdict is
  data; it does not get to depend on the theme's brand colour. It was duplicated
  across **four** files (LibraryTree, TableView, SampleDetails, StatsView), now
  consistent for the first time.
- **`--c-nostr`.** `mauve` was *also* the published-clip dot, which in mono
  collapses into "not sampled". Split to what it always meant; the `released`
  chip moved with it.
- Same lesson as ndisc's `--c-nostr` vs `--c-warn`: **a state riding on a brand
  token is a bug waiting for a theme change.** The theme did not just restyle the
  app — it audited it.
- *Known softness:* the tri-state clip-dot filter still greys "no clip" close to
  "all" in mono. The tooltip carries it, and it is a control you drive rather than
  read — but it is the theme's weakest spot.

## 0.2.12 — 2026-07-14

- **Bitrate came from the CONTAINER, not the audio stream.** v0.2.11 reported
  half the MP3 library as "over 320 kbps" — a rate MP3 cannot produce. Container
  bitrate counts embedded cover art and ID3 tags, so a 320 kbps CBR MP3 with a
  JPEG in it probes at 322. Corrected: 55.9% of the MP3s are 320 CBR, 7.9% under
  128, and nothing above 320.
- The same mistake as mapping artwork into a sample clip, made twice in one day:
  **ask for the audio, not the file.** Now reads the stream's `bit_rate` with the
  container's as a fallback (first-key-wins parsing gives that precedence for
  free, since ffprobe prints stream fields before format fields).

## 0.2.11 — 2026-07-14

- **The stats view could say 44% of the library was lossless. It could not say
  what the library was MADE of** — the codec lived only inside a free-text `info`
  string (`"lossy · codec=mp3"`), and bit depth, bitrate and channel count were
  never captured at all.
- The scanner already ran an ffprobe per file; it now pulls **five fields in that
  same call** instead of two — so the extra data is free. They land as structured
  `Option` fields with `serde(default)`, so a report written before this still
  loads (it just has no detail until the next scan, and the view says so rather
  than rendering empty charts).
- **Keyed ffprobe output.** ffprobe emits fields in *its* order, not the requested
  one, so positional parsing was a trap waiting for the first file that omits a
  field. `"N/A"` (a lossy codec has no bit depth) is dropped rather than parsed
  into a bogus zero.
- New sections: **codec / sample rate / bit depth / channels**, plus a separate
  **lossy-bitrate** breakdown with 320 kbps on its own row — a 320 kbps MP3 and a
  96 kbps one are both just `LOSSY`, and the verdict cannot tell them apart.
- The verdicts **judge** the audio (spectral analysis); these breakdowns
  **describe** what it is (file headers). Different questions.

## 0.2.10 — 2026-07-14

### The source library is now guarded
- **`/data/music` is the only irreplaceable thing here** — the clip tree is
  derived and regenerates in minutes, the report is a cache. The old guard asked
  *"is the target inside `dest`?"* — but **`dest` is a user-editable text field**.
  Point it at the library by typo and an orphan prune would have destroyed it
  **with the guard's blessing**.
- Every delete now routes through `guard_deletable()`, which refuses if the target
  is inside the source library (whatever `dest` claims), if `dest` is or contains
  the source library, or if the target is outside `dest`. **Four tests.**

### Drift detection
- The scan report is a snapshot, and everything downstream — the Library tree, the
  filters, the sampler's scope — reads it **as if it were disk**. Nothing ever
  said otherwise. ntree's own video-normalize renames files out from under its own
  report; the sampler then spent three runs failing on paths that no longer
  existed.
- New `library_drift` walks the root and diffs **both ways**: on disk but
  unindexed (the sampler cannot see these), and indexed but gone (it will try them
  and fail). Cheap — a walk, no analysis. No report returns `null`: nothing to
  compare against is not drift.

### File-grain orphans
- The orphan check was **folder-grain**, and structurally blind to a clip whose
  source was renamed *inside a still-valid release*. Renaming 14 tracks left 14
  orphan clips it could never have seen.

## 0.2.9 — 2026-07-14

- Sample and Publish were overriding `Section`'s border colour, which made them
  read as a different kind of box from Library and Radio. Tint dropped.

## 0.2.8 — 2026-07-14

**A 12k-track mass sample of the ndisc-published discography flushed out four
bugs. The last one is why the other three took three runs to find.**

- **THE ORPHAN PRUNE WAS DELETING GOOD CLIPS.** `splitPath`'s `release` absorbs
  every middle segment (`"The The/Hyena"`), while the orphan test truncated the
  clip folder to two segments (`"Soundtracks/The The"`). They could **never**
  match for anything nested deeper than `artist/release` — every category folder
  and **every multi-disc release** — and that list feeds a delete button. **152
  clips went to the trash** (recovered). The clip tree mirrors the source tree, so
  the relpath *is* the key: compare the mirrored path to the mirrored path, do not
  re-derive it. Also guards the worse latent case: with no scan loaded,
  `sourceRels` is empty and **every** clip folder looked orphaned.
- **PIPE-BUFFER DEADLOCK.** `run_with_timeout` piped stdout/stderr and waited
  **without draining them**. A pipe holds ~64 KB; once full the child blocks on
  write and can never exit — so the 60s timeout killed a process that was doing
  nothing but waiting for us to read. One mp3 emitted **259 KB** of ffmpeg
  warnings. Those files were never slow. Standalone runs never showed it because
  **every shell drains as it goes**.
- **BROKEN COVER ART KILLED GOOD AUDIO.** The clip command mapped every stream,
  including embedded artwork. Plenty of tags lie about their own format (an APIC
  frame declaring PNG while holding JPEG bytes), and when the picture fails to
  decode ffmpeg **aborts the whole conversion and writes nothing**. Adds `-vn`.
  A clip is audio.
- **FAILURES NOW SAY WHY.** The backend had always built an error list and the UI
  **threw it away**. "14 failed" is unactionable and sent us guessing at ffmpeg
  from the outside. The moment reasons surfaced, the answer was plain: *"No such
  file or directory"* — a **stale scan report** still pointing at the `.avi`/`.mpg`
  files ntree's own video-normalize had turned into `.mp4`.
- Also reconciles video scope: the batch Scissors always sampled videos (their
  audio is legitimate) while the per-release Scissors excluded them and the code
  claimed they were "never analysed or sampled". Now both include them.

**Result: 12,407 of 12,407 tracks across the 1,609 released releases carry a
clip. No duplicates, no orphans.**

## 0.2.7 — 2026-07-13

*Tagged at the end of a six-week, 37-commit stretch (2026-06-16 → 07-13).*

### Video — the "Normalize videos" op
- **Census (part A)** — read-only `classify_videos`, bucketing every video into
  *plays* / *remux* / *audioFix* / *transcode*. Order-independent ffprobe parse.
- **Normalize (part B)** — `normalize_videos`: temp → backup → swap, originals
  never deleted. Per-bucket scope, default sibling backup folder.
- **Failures report WHY** (`a8743a2`) — backup-folder permission errors, ffmpeg's
  last stderr line, name collisions, "converted but could not put it in place".
  *(The `/data` partition is root-owned, so the default sibling backup path is
  unwritable — a "0 converted, 3 failed" that looked like a tool bug.)*

### Library, table, layout
- **Three-column `[ Sample · Library · Radio ]`** layout with collapse flanks.
- **Files table virtualized**, 2000-row cap dropped; in-table filter over
  artist / release / file.
- Scanner + Destination merged into one **Source & destination** panel; DB +
  config consolidated into `lib/library`; NOSTR moved to a header chip.
- **Mirror-tree folder management** (add / trash-to-OS-trash).
- Leaf → **dot vocabulary**; stats page; ndisc count-badge + chip language
  adopted; leaf-dots right-to-left fill synced with ndisc.
- **Video files recognised and displayed** (full media spectrum) — shared
  `VIDEO_EXTS` with the suite; markers only.
- Renamed **ndisc.tree → ntree** (header, dock name).

### Packaging
- `.deb` now declares the runtime dependencies ntree shells out to.

## 0.2.6 — 2026-05-27

- **Library + Filter merge.** `Filters` stripped of its own Section and collapse
  state (now a bare controls div); `LibraryTree` similarly returns a bare fragment
  with no Section wrapper of its own — the parent Library Section owns both.
- Scan stats relocated; more vivid alert/warn treatment.

## 0.2.5 — 2026-05-27

- Major right-column and top-row reshuffle plus a pile of UI compression.
  Functionally similar to 0.2.4 — no new wire format, no new commands — but the
  surface area is much tighter.

## 0.2.4 — 2026-05-27

- **End-to-end clip workflow: sample → play → publish.** Plus a Scanner / Mirror
  top sub-row and a verdict-bar treatment in the library tree.

## 0.2.3 — 2026-05-27

- **Closes the "what's already sampled" gap.** The workspace dest is walked on
  start, on dest change, and after each sample run; the resulting source
  signatures drive both the LibraryTree tints and a new filter.

## 0.2.2 — 2026-05-26

- **Selective sampling, end to end**, and non-FLAC audio is acknowledged instead
  of being pretended out of existence. Centred library-health module; per-panel
  collapsing.

## 0.2.1 — 2026-05-26

- Scanner robustness: **Stop button**, per-file ffmpeg/ffprobe timeout, 30s decode
  cap. Adopts ndisc's release workflow as the first Release.
