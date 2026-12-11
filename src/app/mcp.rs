//! The MCP server (SPEC §16, §17): the daemon serves it over Streamable HTTP on 127.0.0.1 with a bearer
//! token, `strobe mcp` over stdio. Each tool is exactly a CLI command: same arguments, same JSON.

use super::{Output, dispatch};
use crate::cli::{self, Args, Kind};
use crate::host::{http, paths};
use crate::model::{Error, Result};
use crate::store;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 47575;

pub fn instructions() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "strobe".into());
    format!("strobe: measure performance (web pages, Electron apps, any process). Load the \"strobe\" skill before using strobe tools. CLI: {exe}")
}

/// One MCP tool: exactly a CLI command (SPEC §17). Its inputs are the command's positional arguments,
/// by name, and the CLI flags it takes, whose JSON types come from the CLI's flag table (`cli::FLAGS`).
struct Tool {
    name: &'static str,
    description: &'static str,
    /// Positional arguments: input name, description.
    args: &'static [(&'static str, &'static str)],
    /// CLI flags: name, description.
    flags: &'static [(&'static str, &'static str)],
    /// Inputs every call must give.
    required: &'static [&'static str],
    /// Whether it may outlast the call (`timeout`, then it keeps running in the daemon).
    long: bool,
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "status",
        description: "Environment, validity preflight (load, power, browser, engine, calibration), recent recordings and experiments, and the disk strobe's files take with what `strobe prune` (CLI only) frees.",
        args: &[],
        flags: &[
            ("fast", "skip the 3 s idle-load sample"),
            ("calibrate", "run the full calibration"),
            ("disk", "walk all of strobe's files again: each category's size and reclaimable bytes"),
            ("unit", "how the text prints times: us (default: microseconds, digits grouped), ms or s; structuredContent keeps each metric's unit (ms)"),
        ],
        required: &[],
        long: false,
    },
    Tool {
        name: "record",
        description: "Record one target on one timeline. Returns a handle (rec_…) and headline frame, main-thread and CPU metrics. Targets: https://… (strobe launches Chromium), wir:[<selector>] (an open Safari tab on a USB-cabled iPhone over Web Inspector, read-only attribution), app:<id>, exe:<path>, cdp:<port>, pid:<n>, file:<path> (import). With bench (file#case), records that bench case (it drives the app) with the attribution probes; target then names one of the bench file's targets.",
        args: &[(
            "target",
            "https://…, a local page.html (or file:page.html), wir:[<selector>] (iOS Safari tab over USB Web Inspector), app:<id> (a strobe.json profile, Electron or native), exe:<path>, cdp:<port>, pid:<n>, proc:<name>, or file:<path> (a trace to import); with bench: a target name from the bench file",
        )],
        flags: &[
            ("for", "duration, e.g. 10s (default 10s)"),
            (
                "probes",
                "timing (default), attribution (CPU stacks, allocations, forced layouts, GC, a heap snapshot) or memory (a heap snapshot); pid:/proc: targets also deep; native targets (pid:, a native app) also waits: deep plus off-CPU waits and who woke each thread (query view waits), which costs the target at every context switch and refuses NoWaits (exit 4) where this OS or setup cannot take them. With bench: attribution (default) or waits; memory exits 2 (the attribution block already ends with a heap snapshot; a leak run is the bench tool with probes memory)",
            ),
            ("native", "exe:<path> is a native app (no browser engine): recorded from outside: CPU, thread wakes, IO, GPU, memory, the UI thread's CPU and what reached the screen"),
            ("app", "exe:<path>: the strobe.json app profile it borrows"),
            ("windowless", "a native app that shows no window (a tray app, a service): no window waited for or placed, nothing on screen measured, as native(…, { window: false })"),
            ("headless", "draw off screen: attribution data stays meaningful, frame metrics do not"),
            ("wayland", "Linux: a native app (or with bench, the file's native targets) on a headless Wayland compositor strobe starts (sway); frames and input latency refused (Headless)"),
            (
                "emulate",
                "a page strobe launches as mobile (a phone: 390x844, coarse pointer, no hover, touch, the browser's Android user agent; scale 3 headless) or touch (a desktop with a touch screen); a desktop without it; Chromium and Firefox",
            ),
            (
                "engine",
                "a page's browser engine: chromium (default), firefox (CPU, GPU, memory and OS frames, no trace; probes attribution runs Firefox's own profiler and about:memory; probes memory refuses) or webkit (Safari headed on macOS; WebKitGTK on Linux, headed, or headless under xvfb-run; WPE headless sees a touch device and refuses DeviceMismatch; no attribution or memory probes)",
            ),
            (
                "mobile",
                "true, or an adb serial: the page in Chrome on an Android phone (or emulator) over adb instead of a desktop browser; the phone's own screen and touch, no emulation; a timed recording is refused on an emulator (Emulator) or over Wi-Fi (WirelessTransport); on a phone (not an emulator) strobe drives only a Chrome channel given to it once (strobe up --mobile=<serial> --channel canary)",
            ),
            ("served", "folder the target's http origin serves, to resolve source-mapped frames to files on disk"),
            ("style", "also trace what invalidated style (query <rec> style)"),
            ("os-frames", "a Chromium record also takes the OS present events beside its trace"),
            ("until-line", "native app: start recording when it prints a line matching this regex (instead of after a 3 s settle)"),
            ("stop-line", "native app: stop recording when it prints a line matching this regex"),
            ("bench", "<file.bench.ts>#<case>: record that bench case (a case glob works) instead of a target"),
            ("head", "with bench: the variant to record (required through the daemon; stdio: default .)"),
            ("gpu-cache", "a native app (not with bench, where the bench target's gpuCache decides): warm or cold GPU shader caches (default warm)"),
            ("params", "with bench: k=v,k2=v2"),
            ("runs", "with bench: measured runs (default 5)"),
            ("seed", "with bench: the seed of ctx.seed and ctx.random() (a 32-bit unsigned integer; default: drawn, and printed)"),
            ("pin", "with bench: auto, none, ccdN or a CPU list"),
            ("power", "high (default for timed recordings) or keep"),
            ("video", "also film the recording (timing perturbed): the window's screen (headed) or a Chromium page's renderer (headless); report recording <rec> plays it with its input markers"),
            (
                "max-time",
                "e.g. 10m: with bench, no wait (the bench slot, a locked session, a launch that runs again) runs past it; a timed recording's wait for the bench slot ends there (exit 124, ConcurrentBench)",
            ),
            ("unit", "how the text prints times: us (default: microseconds, digits grouped), ms or s; structuredContent keeps each metric's unit (ms)"),
        ],
        required: &[],
        long: true,
    },
    Tool {
        name: "bench",
        description: "Run a .bench.ts file: a timed comparison pairs fresh launches (A B, B A …) for each series (case × target × params). A worse verdict is not an error: read series[].primary.verdict_kind. In comparisons, single-build block runs and leak runs, a refusal specific to one series ends only that series; the rest of the file runs. If every non-gap primary is refused, the run exits 4. A server hosted in a script() target is probed from strobe's own threads when setup calls ctx.httpProbe({ url, authorization, expect }): declare http.latency.p95 or http.timeouts, and cpu.main for its main thread alone (the runnable example: node_modules/@hona/strobe/README.md). On a shared CI runner (GitHub-hosted) timing is refused (SharedRunner): check (with base and noworse on exact counters) and leak runs work there. Long runs continue in the daemon: then query the returned exp_… with view progress. stop asks a running experiment to stop (at once while it waits, else after its block); resume goes on with a stopped one.",
        args: &[("file", "absolute path to the .bench.ts file (not with stop or resume)")],
        flags: &[
            (
                "head",
                "variant under test: an absolute directory, a git ref, exe:<absolute path>, url:<href>, cmd:<line> (a cli() target's command line); or a target of the file, target[=variant] (target:name to disambiguate), for an implementation comparison (required through the daemon, whose working folder is not your project; stdio: default .)",
            ),
            (
                "base",
                "baseline variant: an absolute directory, a git ref (e.g. origin/dev), url:<href>, cmd:<line> (a cli() target's command line); or a target of the file, target[=variant]: base and head naming two targets compare two implementations",
            ),
            ("aa", "same build on both sides (checks the method)"),
            (
                "check",
                "validate the workload without a timing verdict. With a base build, check each case on base then head. A base build error stops the check before the case runs; a run defect on either side fails the case (1). A primary the target, engine or display cannot measure is listed as refused. All non-gap cases refused: 4. Two bare target names check parity on the current build, not counters against a base build.",
            ),
            (
                "batch",
                "with check: up to N run cases per launch (one prepare and setup), each held to the launch's start after its reset; a failing or dirty case ends its launch and the next case gets a fresh one",
            ),
            ("headless", "page targets in a headless browser (check and timed blocks): no display needed, runs through a locked session; frame, input-latency and GPU-use metrics refused (Headless)"),
            ("engine", "page targets' browser engine: chromium, firefox or webkit; the file's targets of that engine, else every page target in it"),
            ("wayland", "Linux: the file's native targets on a headless Wayland compositor strobe starts per launch (sway): no display needed; frame and input-latency metrics refused (Headless)"),
            (
                "mobile",
                "true, or an adb serial: the file's phone targets (emulate: \"mobile\") run in Chrome on an Android phone over adb instead of being emulated (every other target refused NotForTarget); timed blocks are refused on an emulator (Emulator; check and leak runs run there) or over Wi-Fi (WirelessTransport); on a phone (not an emulator) strobe drives only a Chrome channel given to it once (strobe up --mobile=<serial> --channel canary)",
            ),
            ("blocks", "N timed blocks of head alone and their values, nothing compared (what track records for a commit)"),
            ("filter", "case names, comma-separated; exact unless a name holds * (a glob)"),
            ("target", "target names from the file, comma-separated"),
            ("params", "k=v,k2=v2, or all (adds every parameter's more values)"),
            ("primary", "override the case's primary metric"),
            ("equivalence", "equivalence bound in % (default 2)"),
            (
                "noworse",
                "non-inferiority: 2% asks whether head's primary is at most 2% worse; metric=2%,metric2=5% sets margins per metric. Timed verdicts: no worse, worse or unclear; worse is not an error. Only exact counters default to 0%; a bare other metric is a usage error (2). With check and a base build: exact counters only (count.*, net.requests, net.bytes, tty.frames, dom.nodes). no_worse passes; worse, unstable, missing or not_compared fails (1). For a count.* named only by the flag, once a block of either side counted it, blocks in that series that neither counted nor refused it read 0. If neither side counted it, it gets no row there. No case failed but no counter compared: exit 4 with passed false, even when every case was a parity gap. If both sides refused every counter, read the refused lines. For Uncounted, check the spelling against ctx.count; declare a conditional counter in its case's metrics to compare 0 with 0.",
            ),
            (
                "plan",
                "do not run the bench: estimate pairs and minutes from earlier runs and checks here; include builds and the bench slot's queue. A series with no measured block time here reports unknown (null). With pilot, run four pairs first",
            ),
            ("effect", "with plan: the expected change of the primary in % (default: what the last run of the series measured, else 0)"),
            ("pilot", "with plan: run 4 pairs first to learn the spread"),
            ("pairs", "auto (default) or a number"),
            ("runs", "measured runs per block (default 5); with check: N runs in each case's one launch, no warmup, its value their median with the lowest and highest run"),
            (
                "probes",
                "timing skips attribution blocks; memory runs a leak run per variant (no base needed; not with check, which takes no heap snapshot: one case's heap is strobe record --bench <file>#<case>); waits adds off-CPU waits to native attribution blocks (with why always)",
            ),
            (
                "repeat",
                "leak run: N runs to the middle snapshot and N more to the last (default 10); with check: R fresh cold launches per case (from 2), the median over them and each launch's value (not with batch or video)",
            ),
            ("seed", "the seed of the bench file's ctx.seed and ctx.random() (a 32-bit unsigned integer): replays a seeded workload; default: drawn, kept in result.json plan.seed and printed"),
            ("bisect", "good..bad: find the commit on the first-parent line that moved the primary (one series)"),
            (
                "pin",
                "auto (the V-Cache CCD; equal CCDs: the first; a hybrid CPU: its fastest cores; otherwise all but the last 1-2 whole cores; fewer than 4 cores, more than 64 CPUs or macOS: unpinned), none, ccdN, or a CPU list",
            ),
            ("power", "high (default: the fastest plan for the run, restored after) or keep"),
            ("reserve-cpus", "auto (default: this user's other processes kept off the target's CPUs during timed blocks, put back after; Windows and Linux), on (every block, check too) or off"),
            ("why", "attribution blocks: auto (default, only when the primary differs), always, never"),
            ("trace", "timing-block trace: lean (default) or full"),
            ("keep", "keep every block's recording"),
            ("pixels", "also compare base and head at the case's page.snapshot()s"),
            ("pixels-only", "only compare snapshots, no timing"),
            ("video", "film untimed: with check the check run; on a comparison one warmed run per side after every timed pair (never in them); report experiment <exp> plays both side by side"),
            ("style", "attribution blocks also trace what invalidated style"),
            (
                "max-time",
                "the run's deadline, e.g. 30m: no series, pair or wait (the bench slot, busy CPUs, a locked session, a launch that runs again) starts or runs past it; a comparison keeps its verdicts, a check stops (exit 124, resumable)",
            ),
            ("unlock-wait", "a series that needs a presenting window waits at most this long for an unlock, or on macOS for nobody to use the Mac (default: no limit), e.g. 2h"),
            ("require-verdict", "comparison or leak run: exit 5 if undecided, 4 if any primary is refused or a journey is a parity gap. Bisect: exit 5 if its outcome is unclear"),
            ("require-parity", "implementation comparisons: exit 4 when a journey is a parity gap (one side cannot run it)"),
            ("stop", "exp_… (a unique prefix works): ask that running experiment to stop; it keeps what finished"),
            ("resume", "exp_…: go on with a stopped experiment from its finished pairs"),
            ("unit", "how the text prints times: us (default: microseconds, digits grouped), ms or s; structuredContent keeps each metric's unit (ms)"),
        ],
        required: &[],
        long: true,
    },
    Tool {
        name: "query",
        description: "Views over a recording (rec_…) or experiment (exp_…): summary, frames, threads, hotspots (CPU self time by function|file|package with full stacks), alloc (bytes allocated by function|file|package with full stacks), layout (forced layouts and style recalcs by the call that forced them), shifts (the largest layout shifts and the elements they moved), gc (collections and GC time per run), heap (live objects by class with retained sizes, detached DOM, retainer paths), leaks (memory recordings: objects from the first half still alive at the end, with retainer paths), memory (by process, layer or allocator), insights (rules with evidence: dominant-thread, off-cpu-bound, hot-function, http-stalls, forced-layout, gc-pressure, …; exp_…: insights per series: verdict or status, ranked suspects, the warnings that bear on it, the commands to run next), waits (a native capture taken with probes waits: off-CPU time by the stack each thread waited at, blocked or runnable, and who woke it); those need attribution recordings; http (a bench block's HTTP probe from ctx.httpProbe: idle control against the measured runs, p50/p95/max with timeouts censored, errors, missed sends, the probe's CPU, and stalled cohorts; exp_… lists its probe blocks; rec_a..rec_b side by side); actions (a bench block's recording, or exp_… for its kept recordings and check cases: what the hooks sent the target in order, with hook, run, phase, outcome; typed text, act values, ctx.call arguments and ctx.exec lines redacted unless reveal); inputs (each measured input of a recording from OS presents or a Chromium trace: its run and time, what proved its change, the frames around it, its latency or why it gave none, busy with why, and the delay it needed); sql (Perfetto trace_processor SQL; a recording without a Chrome trace is queried in the Perfetto trace strobe open builds, built on first use), runs (every run of a block recording, warmup and unmeasured runs too: run.duration, cpu.work, main-thread time, whether it was measured), progress (running experiments). rec_a..rec_b compares two recordings in hotspots, alloc, layout, style, threads, frames, summary, heap and memory: per-run deltas and the stacks where they concentrate; exp_… with one of those views (other than summary) compares each series' base..head attribution recordings. Tracked history (strobe track): handle history lists this device's series (or history <ser_…|bench file> one series' points with intervals), handle changes lists suspected and confirmed changes with their paired A/B and culprit; handle ser_… takes views history and changes.",
        args: &[
            (
                "handle",
                "rec_…, exp_… (a unique prefix works) or rec_a..rec_b; history, changes or ser_… for tracked history; or the absolute path of a result.json, a meta.json or the folder of either (read as it is, nothing written beside it; a folder holding a link or junction is refused)",
            ),
            (
                "view",
                "summary (default), frames, inputs (each measured input: its change, frames around it, latency or why busy), threads (a native recording: its threads' wakes, CPU, names), hotspots, waits, alloc, layout, style, shifts, gc, heap, leaks, memory, http, log (wir: console, device logs and crashes), network (wir: network waterfall), insights, actions, sql, runs (every run, including warmup), progress. Experiments take summary, progress, insights, actions, http and the base..head views. A check forwards a single source; with several cases or launches it lists only recordings that answer. Distinct failures are in recording_errors.",
            ),
            ("sql", "SQL for the sql view"),
        ],
        flags: &[
            ("by", "hotspots, waits and alloc: function, file, package; memory: process, layer, allocator"),
            (
                "source",
                "log: console, device or crash; hotspots: host (a script target's whole host process: startup, setup, warmup, runs, resets, with a by-lifecycle split; its measured runs by default), startup (the host's spawn until it said ready: the runtime's boot, strobe's host and the target's static imports) or setup (the bench file's setup: what it called in the target, a server's dynamic imports among them)",
            ),
            ("top", "rows (default 15; inputs: 100, the rest counted)"),
            (
                "reveal",
                "heap: show string values (redacted by default; snapshots can hold user content); log and network: show raw Cookie/Authorization/Bearer values and secret query parameters; actions: show typed text, act values, ctx.call arguments and ctx.exec lines",
            ),
            ("at", "memory: which census (0 the first, -1 the last, default the last)"),
            ("native", "hotspots: the native stacks"),
            ("thread", "hotspots and waits of a native recording: one thread by name"),
            ("pid", "hotspots of a native recording: one process by pid or executable name"),
            ("sort", "hotspots: self (default) or total"),
            ("case", "one case's runs in a --batch recording; for a check's profile view, select that case's kept profile (name or label)"),
            ("phase", "hotspots (a native recording, or a script's measured runs), waits, actions and http: one phase"),
            ("timeline", "threads: each thread's CPU per second from the launch"),
            ("unit", "how the text prints times: us (default: microseconds, digits grouped), ms or s; structuredContent keeps each metric's unit (ms)"),
        ],
        required: &["handle"],
        long: false,
    },
    Tool {
        name: "report",
        description: "Write a self-contained HTML (or markdown) report from a recording or experiment and return its path, to show in the Review pane.",
        args: &[
            (
                "handle",
                "rec_…, exp_… or ser_… (a tracked series); a .bench.ts file for its tracked history; or an absolute path to result.json, meta.json or their folder. For path inputs, md, pr and summary return Markdown without writing a report file; HTML, cards and badges go to strobe's run/reports folder unless out is given.",
            ),
            ("view", "experiment, recording or history (default from the handle)"),
        ],
        flags: &[
            (
                "format",
                "html (default), md, pr (an experiment's pull request block), summary (short GitHub Markdown for a CI job's summary page: a check's exact counters, a leak run's growth, a comparison's PR block without images), card (its result as a 1200×630 PNG) or badge (an SVG badge); a recording's report is html or md. Any other is an error before anything is written. pr, summary, card and badge are public: every string of the result is scrubbed first (no other program's name or window title, no person's folder; a plain folder variant reads <base folder> or <head folder>)",
            ),
            ("out", "where to write it"),
            ("theme", "card and badge: light, dark or auto"),
            ("update-pr", "with format pr: put the block in this pull request's body through gh"),
            ("repo", "with update-pr: owner/repo"),
            ("force", "with update-pr: replace a block another experiment wrote"),
            ("no-card", "with update-pr: no result card or badges"),
            (
                "labels",
                "format pr or card: the two sides' names, base then head, comma-separated (default: Before and This PR when head is the working tree or HEAD, and with update-pr at the pull request's head commit; else each side's commit; an A/A run Base (A/A) and Head (A/A))",
            ),
            ("badge-url", "with format badge: print a shields.io URL"),
            ("scoreboard", "with format badge, for an implementation comparison: its journeys' scoreboard (vs <base> | better in 4/5 · 1 gap)"),
            ("unit", "how the text prints times: us (default: microseconds, digits grouped), ms or s; structuredContent keeps each metric's unit (ms)"),
        ],
        required: &["handle"],
        long: false,
    },
    Tool {
        name: "look",
        description: "Look at a target without measuring it, as strobe sees it: a page in a headless Chromium (title, address, headings, visible text, console messages and uncaught errors, a screenshot), a native app in an isolated home (window titles, its accessibility tree's headings and keyed elements, what a case's expect matches), a windowless app (whether it kept running, how it ended, what it printed), a terminal program on strobe's own terminal (its grid and the modes it set), or an open Safari tab on a USB-cabled iPhone. Exit 124 (a result with problems) when it never loaded or --until never showed.",
        args: &[(
            "target",
            "https://…, a local page.html, app:<id>, exe:<absolute path>, tty:<command> or wir:[<selector>]; pid:, proc:, cdp:, ws:// (record attaches to those) and node:, bun: (a bench file's script() target) are usage errors",
        )],
        flags: &[
            ("until", "wait for this selector (a page's CSS, a native app's accessibility selector, text=… on a terminal; image=<png> an image anchor)"),
            ("wait", "settle time after the load or --until (page 1s, app 2s: a windowless app is watched that long)"),
            ("timeout", "how long the load, the window or --until may take (page 30s, app 30s)"),
            ("out", "the screenshot's path (absolute through the daemon): a page, a native app's main window, a terminal's grid"),
            ("size", "a page's viewport WIDTHxHEIGHT (default 1280x800), or a terminal's COLSxROWS (120x40)"),
            ("scale", "a page's device scale factor"),
            ("chars", "a page's visible text, at most this many characters (default 4000)"),
            ("full", "a page: shoot the whole page"),
            ("element", "a page: shoot only the first visible element this selector matches"),
            ("headed", "a page in a visible browser window instead of headless"),
            ("mobile", "true, or an adb serial: the page in Chrome on an Android phone or emulator"),
            ("app", "exe:<path>: the strobe.json app profile it borrows"),
            ("build", "app:<id>: build this checkout with strobe.json's build first and look at that executable (not through the daemon)"),
            ("keys", "a native app: list at most this many keyed elements (default 40)"),
            ("windowless", "a native app that shows no window (a tray app, a service, a command): no window waited for; whether it kept running over wait, how it ended, the last lines it printed"),
            ("wayland", "Linux: the native app on a headless Wayland compositor strobe starts"),
            ("home", "a seed folder copied into the app's or program's isolated home"),
            ("type", "tty: text to type once --until showed"),
            ("press", "tty: a key or chord to press once --until showed"),
            ("unit", "how the text prints times: us (default: microseconds, digits grouped), ms or s; structuredContent keeps each metric's unit (ms)"),
        ],
        required: &["target"],
        long: false,
    },
    Tool {
        name: "config",
        description: "Check a project's strobe.json (over the user's own) without a bench, read-only: where it is, each app profile resolved for this OS (its executable, guards, window), and the build and serve commands with the folders they run in. A problem is an error naming it.",
        args: &[("dir", "the project folder, absolute (default: the folder strobe runs in; required through the daemon)")],
        flags: &[],
        required: &[],
        long: false,
    },
    Tool {
        name: "init",
        description: "Write a project's first bench from what its files say (package.json scripts, exports, module, types, main and bin; a Cargo.toml's binaries; an index.html): a strobe.json linked to its schema and a runnable perf/smoke.bench.ts (with perf/serve.ts for a web app, perf/lib.ts for a library, perf/server.ts for a server), then the commands that check them (config, bench --check). Never replaces a file that is there without force.",
        args: &[("dir", "the project folder, absolute (default: the folder strobe runs in; required through the daemon)")],
        flags: &[
            ("target", "what to bench: web, lib, server, native, electron, tty or cli (default: guessed from the folder's files)"),
            ("force", "replace strobe.json and the bench files when they are there"),
        ],
        required: &[],
        long: false,
    },
];

fn tools() -> Value {
    let list: Vec<Value> = TOOLS
        .iter()
        .map(|t| {
            let mut props = serde_json::Map::new();
            for (k, d) in t.args {
                props.insert(k.to_string(), json!({ "type": "string", "description": d }));
            }
            for (k, d) in t.flags {
                let ty = match cli::kind(k) {
                    Some(Kind::Switch) => json!("boolean"),
                    Some(Kind::Number) => json!("number"),
                    Some(Kind::Optional) => json!(["boolean", "string"]),
                    Some(Kind::Value) | None => json!("string"),
                };
                props.insert(k.to_string(), json!({ "type": ty, "description": d }));
            }
            if t.long {
                props.insert("timeout".into(), json!({ "type": "number", "description": "seconds before returning while it keeps running (default 600)" }));
            }
            json!({ "name": t.name, "description": t.description, "inputSchema": { "type": "object", "required": t.required, "properties": props } })
        })
        .collect();
    Value::Array(list)
}

/// Turns a tool call into CLI arguments, so MCP and the CLI share one code path. Refuses an input the
/// tool does not have, or one of the wrong type, instead of passing it on.
fn to_args(name: &str, input: &Value) -> Result<(Vec<String>, u64, Option<String>)> {
    let tool = TOOLS.iter().find(|t| t.name == name).ok_or_else(|| Error::usage(format!("unknown tool {name}")))?;
    let empty = serde_json::Map::new();
    let obj = match input {
        Value::Object(o) => o,
        Value::Null => &empty,
        _ => return Err(Error::usage(format!("{name}: arguments must be an object"))),
    };
    let mut flags: Vec<String> = Vec::new();
    for (k, v) in obj {
        if tool.long && k == "timeout" {
            if !(v.is_null() || v.as_u64().is_some() || v.as_str().is_some_and(|s| s.trim().parse::<u64>().is_ok())) {
                return Err(Error::usage(format!("{name}: timeout is a whole number of seconds, not {v}")));
            }
            continue;
        }
        if tool.args.iter().any(|(a, _)| a == k) {
            if !(v.is_string() || v.is_number() || v.is_null()) {
                return Err(Error::usage(format!("{name}: {k} is a string")));
            }
            continue;
        }
        if !tool.flags.iter().any(|(f, _)| f == k) {
            let all: Vec<&str> = tool.args.iter().map(|a| a.0).chain(tool.flags.iter().map(|f| f.0)).collect();
            return Err(Error::usage(format!("{name} has no input {k}; it takes {}", all.join(", "))));
        }
        match (cli::kind(k), v) {
            (_, Value::Null) | (Some(Kind::Switch), Value::Bool(false)) => {}
            (Some(Kind::Switch), Value::Bool(true)) => flags.push(format!("--{k}")),
            (Some(Kind::Switch), _) => return Err(Error::usage(format!("{name}: {k} is a boolean"))),
            (Some(Kind::Number), Value::Number(n)) => flags.extend([format!("--{k}"), n.to_string()]),
            (Some(Kind::Number), Value::String(s)) if s.trim_end_matches('%').parse::<f64>().is_ok() => flags.extend([format!("--{k}"), s.clone()]),
            (Some(Kind::Number), _) => return Err(Error::usage(format!("{name}: {k} is a number"))),
            (Some(Kind::Optional), Value::Bool(false)) => {}
            (Some(Kind::Optional), Value::Bool(true)) => flags.push(format!("--{k}")),
            (Some(Kind::Optional), Value::String(s)) => flags.push(if s.is_empty() { format!("--{k}") } else { format!("--{k}={s}") }),
            (Some(Kind::Optional), _) => return Err(Error::usage(format!("{name}: {k} is true or a string"))),
            (_, Value::String(s)) => flags.extend([format!("--{k}"), s.clone()]),
            (_, Value::Number(n)) => flags.extend([format!("--{k}"), n.to_string()]),
            _ => return Err(Error::usage(format!("{name}: {k} is a string"))),
        }
    }
    for r in tool.required {
        if obj.get(*r).is_none_or(Value::is_null) {
            return Err(Error::usage(format!("{name} needs {r}")));
        }
    }
    let mut a = vec![name.to_string()];
    let get = |k: &str| obj.get(k).and_then(|v| v.as_str().map(str::to_string).or_else(|| (v.is_number()).then(|| v.to_string())));
    let has = |k: &str| obj.get(k).is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
    let mut pending_id = None;
    match name {
        "record" => {
            // A bench case is an experiment (`exp_…`) that keeps its recordings; `target` then picks
            // one of the bench file's targets (`--target`).
            let id = if has("bench") {
                need_head(obj)?;
                if let Some(t) = get("target") {
                    a.extend(["--target".into(), t]);
                }
                store::new_id("exp")
            } else {
                a.push(get("target").ok_or_else(|| Error::usage("record needs target, or bench <file>#<case>"))?);
                store::new_id("rec")
            };
            a.push("--id".into());
            a.push(id.clone());
            pending_id = Some(id);
        }
        "bench" => {
            if has("stop") || has("resume") {
                if has("stop") && has("resume") {
                    return Err(Error::usage("bench: stop or resume, not both"));
                }
                if has("file") {
                    return Err(Error::usage("bench: stop and resume take an experiment, not a file"));
                }
                if let Some(h) = get("resume") {
                    pending_id = super::bench::slot::experiment(&h).ok().map(|(_, id)| id);
                }
            } else {
                a.push(get("file").ok_or_else(|| Error::usage("bench needs file (or stop / resume with an experiment)"))?);
                need_head(obj)?;
                let id = store::new_id("exp");
                a.push("--id".into());
                a.push(id.clone());
                pending_id = Some(id);
            }
        }
        "query" => {
            a.push(get("handle").ok_or_else(|| Error::usage("query needs handle"))?);
            let view = get("view").unwrap_or_else(|| "summary".into());
            a.push(view.clone());
            if view == "sql" {
                a.push(get("sql").ok_or_else(|| Error::usage("the sql view needs sql"))?);
            }
        }
        "report" => {
            let h = get("handle").ok_or_else(|| Error::usage("report needs handle"))?;
            // A tracked series or a bench file's history, an experiment, a recording, or a result's file:
            // without a view, `report <handle>` takes it from what the handle holds (read once).
            if let Some(view) = get("view") {
                a.push(view);
            }
            a.push(h);
        }
        "look" => {
            let target = get("target").ok_or_else(|| Error::usage("look needs target"))?;
            if super::in_daemon() {
                daemon_look(&target, obj)?;
            }
            a.push(target);
        }
        "config" | "init" => match get("dir") {
            Some(d) if super::in_daemon() && std::path::Path::new(&d).is_relative() => {
                return Err(Error::usage(format!("{name}: dir {d:?} is relative, which the daemon would read from its own working folder: give the absolute path")));
            }
            Some(d) => a.push(d),
            None if super::in_daemon() => return Err(Error::usage(format!("{name} needs dir through the daemon: the project folder, absolute; the daemon's working folder is not your project"))),
            None => {}
        },
        _ => {}
    }
    a.extend(flags);
    let timeout = obj.get("timeout").and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())).unwrap_or(600);
    Ok((a, timeout, pending_id))
}

/// In the daemon a bench's `head` has no default: `.` would be the daemon's own working folder (strobe's
/// install folder), not the caller's project, and a relative path (the bench file's too) would name a
/// file under it.
fn need_head(obj: &serde_json::Map<String, Value>) -> Result<()> {
    if !super::in_daemon() {
        return Ok(());
    }
    let relative = |p: &str| std::path::Path::new(p).is_relative();
    let file = obj.get("file").or(obj.get("bench")).and_then(Value::as_str).map(|f| f.rsplit_once('#').map_or(f, |(f, _)| f));
    if let Some(f) = file.filter(|f| relative(f)) {
        return Err(Error::usage(format!("bench file {f:?} is relative, which the daemon would read from its own working folder: give the absolute path")));
    }
    if obj.get("head").and_then(Value::as_str).is_none_or(str::is_empty) {
        return Err(Error::usage(
            "bench needs head through the daemon: the variant under test as an absolute directory, a git ref (git:<ref>), exe:<absolute path>, app:<id>, url:<href> or a target of the file; the daemon's working folder is not your project",
        ));
    }
    for side in ["head", "base"] {
        let Some(spec) = obj.get(side).and_then(Value::as_str) else { continue };
        if let Some(path) = relative_variant(spec) {
            return Err(Error::usage(format!("{side} {spec:?} names {path:?}, a relative path the daemon would read from its own working folder: give the absolute path")));
        }
    }
    Ok(())
}

/// A look through the daemon, whose working folder is strobe's install folder: a relative file or
/// executable, a relative screenshot path, a terminal program and a build of "this checkout" would all be
/// read from there. An `app:<id>` resolves from the user's own strobe.json.
fn daemon_look(target: &str, obj: &serde_json::Map<String, Value>) -> Result<()> {
    let relative = |p: &str| std::path::Path::new(p).is_relative();
    let local = !target.contains("://") && !["app:", "tty:", "wir", "about:", "data:"].iter().any(|p| target.starts_with(p));
    let path = target.strip_prefix("exe:").or(local.then_some(target)).map(|p| p.strip_prefix("file:").unwrap_or(p));
    if let Some(p) = path.filter(|p| relative(p)) {
        return Err(Error::usage(format!("look: {p:?} is relative, which the daemon would read from its own working folder: give the absolute path")));
    }
    if let Some(out) = obj.get("out").and_then(Value::as_str).filter(|o| relative(o)) {
        return Err(Error::usage(format!("look: out {out:?} is relative, which the daemon would write in its own working folder: give the absolute path")));
    }
    if let Some(home) = obj.get("home").and_then(Value::as_str).filter(|h| relative(h)) {
        return Err(Error::usage(format!("look: home {home:?} is relative, which the daemon would read from its own working folder: give the absolute path")));
    }
    let image = obj.get("until").and_then(Value::as_str).and_then(|u| u.strip_prefix("image=")).map(|i| i.split(',').next().unwrap_or(""));
    if let Some(png) = image.filter(|p| relative(p)) {
        return Err(Error::usage(format!("look: until image={png:?} is relative, which the daemon would read from its own working folder: give the absolute path")));
    }
    if target.starts_with("tty:") || obj.get("build").is_some_and(|b| *b == Value::Bool(true)) {
        return Err(Error::usage(
            "look: tty: and build run in the folder strobe runs in, and the daemon's is not your project: use the strobe CLI (or the stdio MCP server, strobe mcp) from the project",
        ));
    }
    Ok(())
}

/// The relative path a variant spec names, if it names one: a folder (`.`, `..`, `./x`, `.\x`, or a
/// relative folder that exists from here) or `exe:<relative>`, also after `<target>=`. A git ref, a
/// target's name, `app:`, `url:` and `git:` name no path.
fn relative_variant(spec: &str) -> Option<&str> {
    // `<target>=<variant>`: a target's name holds no `:` or slash (a URL's query may hold `=`).
    let v = match spec.split_once('=') {
        Some((t, v)) if !t.contains([':', '/', '\\']) => v,
        _ => spec,
    };
    if let Some(exe) = v.strip_prefix("exe:") {
        return std::path::Path::new(exe).is_relative().then_some(exe);
    }
    if ["url:", "git:", "app:", "target:", "cmd:"].iter().any(|p| v.starts_with(p)) {
        return None;
    }
    let dotted = v == "." || v == ".." || ["./", ".\\", "../", "..\\"].iter().any(|p| v.starts_with(p));
    (dotted || (std::path::Path::new(v).is_relative() && std::path::Path::new(v).is_dir())).then_some(v)
}

fn result(out: Output) -> Value {
    json!({ "content": [{ "type": "text", "text": out.text }], "structuredContent": out.json, "isError": false })
}

/// An error's structured content with what strobe left alone in the call (`left_alone`), absent when
/// there was nothing (never null: `schema/result.v1.json`).
fn with_left(mut v: Value, e: &Error) -> Value {
    if let Some(rows) = &e.recording_errors {
        v["recording_errors"] = (**rows).clone();
    }
    if let Some(l) = &e.left_alone {
        v["left_alone"] = (**l).clone();
    }
    v
}

fn call_tool(name: &str, input: &Value) -> Value {
    let (argv, timeout, pending) = match to_args(name, input) {
        Ok(x) => x,
        Err(e) => return json!({ "content": [{ "type": "text", "text": e.message }], "isError": true }),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = Args::parse(argv).and_then(|args| dispatch(&args));
        let _ = tx.send(r);
    });
    match rx.recv_timeout(Duration::from_secs(timeout)) {
        Ok(Ok(out)) => result(out),
        Ok(Err(e)) if e.code == 4 => {
            let text = format!("refused: {}{}", e.message, e.hint.as_ref().map(|h| format!("\nfix: {h}")).unwrap_or_default());
            json!({ "content": [{ "type": "text", "text": text }], "structuredContent": with_left(json!({ "refused": true, "error": e.message, "hint": e.hint, "code": 4, "validator": e.validator() }), &e), "isError": false })
        }
        Ok(Err(e)) => {
            let text = format!("{}{}", e.message, e.hint.as_ref().map(|h| format!("\nfix: {h}")).unwrap_or_default());
            json!({ "content": [{ "type": "text", "text": text }], "structuredContent": with_left(json!({ "error": e.message, "code": e.code, "validator": e.validator() }), &e), "isError": true })
        }
        Err(_) => {
            let id = pending.unwrap_or_default();
            let text = if id.starts_with("rec_") {
                format!("still recording after {timeout} s; it continues in the daemon. Read it with query {{ handle: \"{id}\" }} once it finishes")
            } else {
                format!("still running after {timeout} s; it continues in the daemon. Follow it with query {{ handle: \"{id}\", view: \"progress\" }}")
            };
            json!({ "content": [{ "type": "text", "text": text }], "structuredContent": { "id": id, "state": "running" }, "isError": false })
        }
    }
}

const REVISION: &str = "2026-07-28";

fn server_info() -> Value {
    json!({ "name": "strobe", "version": env!("CARGO_PKG_VERSION") })
}

/// Handles one JSON-RPC message; `None` for notifications.
pub fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?;
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = &msg["params"];
    // HTTP requests from legacy and pooled clients may interleave. The envelope
    // selects the wire format for this request, never for the whole daemon.
    let meta = &params["_meta"];
    let version = meta.get("io.modelcontextprotocol/protocolVersion");
    if method != "server/discover" && version.is_some_and(|v| v != REVISION) {
        return Some(json!({ "jsonrpc": "2.0", "id": id, "error": {
            "code": -32022, "message": "Unsupported protocol version", "data": { "supported": [REVISION] }
        }}));
    }
    let modern = method == "server/discover" || version.is_some();
    if modern && !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
        return Some(json!({ "jsonrpc": "2.0", "id": id, "error": {
            "code": -32602, "message": "Missing client capabilities"
        }}));
    }
    let mut result = match method {
        "server/discover" => json!({
            "supportedVersions": [REVISION],
            "capabilities": { "tools": {} },
            "instructions": instructions(),
        }),
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2025-03-26"),
            "capabilities": { "tools": {} },
            "serverInfo": server_info(),
            "instructions": instructions(),
        }),
        "ping" => json!({}),
        // Never mid-bench: exiting would skip putting back the power plan and CPU sets it changed.
        "strobe/quit" if super::bench::slot::daemon_benching() => {
            return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "a bench runs in the daemon: strobe bench --stop it first" } }));
        }
        "strobe/quit" => {
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                std::process::exit(0);
            });
            json!({})
        }
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            call_tool(name, params.get("arguments").unwrap_or(&json!({})))
        }
        m if m.starts_with("notifications/") => return None,
        other => {
            return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {other}") } }));
        }
    };
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"]["io.modelcontextprotocol/serverInfo"] = server_info();
        if matches!(method, "server/discover" | "tools/list") {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
    }
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

pub fn stdio() -> Result<()> {
    super::QUIET.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::host::spawn::shared_process();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines().map_while(std::result::Result::ok) {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(reply) = handle(&msg) {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub fn token_path() -> std::path::PathBuf {
    paths::state_dir().join("mcp-token")
}

/// The MCP token, created on first use: 32 bytes from the OS's random source as hex, in a file only
/// the user can read (one an older strobe wrote with the umask's mode is rewritten so).
pub fn token() -> Result<String> {
    let p = token_path();
    if let Ok(t) = std::fs::read_to_string(&p)
        && t.trim().len() >= 32
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&p).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
                paths::write_owner_only(&p, t.trim().as_bytes())?;
            }
        }
        return Ok(t.trim().to_string());
    }
    let out = paths::csprng_hex(32)?;
    paths::write_owner_only(&p, out.as_bytes())?;
    Ok(out)
}

pub fn port() -> u16 {
    std::fs::read_to_string(paths::state_dir().join("state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["mcp_port"].as_u64())
        .map(|p| p as u16)
        .unwrap_or(DEFAULT_PORT)
}

/// `strobe daemon`: serves MCP and reports until killed. One per user: exits if the port is taken.
pub fn daemon(_args: &Args) -> Result<()> {
    let port = port();
    let token = token()?;
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| Error::msg(format!("port {port} is taken ({e}); is a strobe daemon already running?")))?;
    let log = paths::state_dir().join("log");
    let _ = std::fs::create_dir_all(&log);
    super::QUIET.store(true, std::sync::atomic::Ordering::Relaxed);
    super::DAEMON.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::host::spawn::shared_process();
    // Tracked branches (`strobe track --schedule`): checked once a minute.
    std::thread::spawn(super::track::daemon_loop);
    std::thread::spawn(follow_installed);
    // What strobes that died left running and their folders (a killed launch, its compositor and
    // buses): ended now and once a minute, so none outlives them for long.
    std::thread::spawn(|| {
        loop {
            // Its own invocation: what it left alone is in the log, never in an MCP call's result.
            let left = crate::host::spawn::left_scope();
            let _ = crate::target::isolate::reap_dead_owners();
            // Already in the log (`spawn::leave`): taken here so no MCP call reports them.
            let _ = left.take();
            drop(left);
            // And caches unused for long, once a day while no bench runs (`prune.json` says what went).
            let _ = super::prune::auto();
            std::thread::sleep(Duration::from_secs(60));
        }
    });
    let handler: Arc<dyn Fn(http::Request) -> http::Response + Send + Sync> = Arc::new(move |req: http::Request| serve(req, port, &token));
    http::serve(listener, handler);
    Ok(())
}

/// An installed daemon whose copy `strobe update` replaced while it ran a bench (the update left it
/// for its bench, and said to run `strobe up` later): once no bench runs in it, the installed build's
/// own `up` restarts the daemon as that build. Checked once a minute; a daemon run from elsewhere (a
/// build folder) is left alone.
fn follow_installed() {
    let dir = super::up::install_dir();
    let mine = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    if mine.as_deref().and_then(|d| std::fs::canonicalize(d).ok()) != std::fs::canonicalize(&dir).ok() {
        return;
    }
    let name = |n: &str| if cfg!(windows) { format!("{n}.exe") } else { n.to_string() };
    // The build id is read out of the whole executable (16 MB): again only when the file changed since
    // it read as this build, not each minute (that read was nearly all of an idle daemon's CPU and IO).
    // A file system that keeps no modification time is read every time.
    let mut same: Option<(std::path::PathBuf, u64, std::time::SystemTime)> = None;
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let daemon = if dir.join(name("strobew")).is_file() { dir.join(name("strobew")) } else { dir.join(name("strobe")) };
        let stamp = std::fs::metadata(&daemon).ok().and_then(|m| Some((daemon.clone(), m.len(), m.modified().ok()?)));
        if stamp.is_some() && stamp == same {
            continue;
        }
        // The new copy's up probes browsers and devices. Defer the read and setup while a shell
        // or MCP bench is registered, including the gaps between its blocks.
        if !super::bench::slot::list().is_empty() {
            continue;
        }
        let Some(installed) = file_build(&daemon) else { continue };
        if installed == build_id() {
            same = stamp;
            continue;
        }
        if !super::bench::slot::list().is_empty() {
            continue;
        }
        if super::up::spawn_detached(&dir.join(name("strobe")), &["up", "--skip", "deep,mcp,calibrate"]).is_ok() {
            return;
        }
    }
}

fn serve(req: http::Request, port: u16, token: &str) -> http::Response {
    // Loopback by its own name, and the daemon's own pages (the Perfetto UI fetches its fonts and wasm
    // in CORS mode): `strobe open`'s own server asks the same.
    if let Some(r) = super::open::refused(&req, port) {
        return r;
    }
    let path = req.path.split('?').next().unwrap_or("/").to_string();
    if let Some(r) = super::open::serve(&req, port, true) {
        return r;
    }
    // A report or a video holds the target's own pixels and data (rule 9): only the daemon's own pages
    // or a person typing the address may fetch them, never another site's page in the browser.
    if (path.starts_with("/report/") || path.starts_with("/video/")) && req.headers.get("sec-fetch-site").is_some_and(|s| s != "same-origin" && s != "none") {
        return http::Response::text(403, "cross-site requests are not allowed");
    }
    // A stored id, exactly: anything else (a prefix, a path, an id not stored) is `not found`, which
    // says nothing of the request or the store.
    if req.method == "GET"
        && let Some(handle) = path.strip_prefix("/report/")
    {
        return match report_html(handle) {
            Ok(html) => http::Response::new(200, "text/html; charset=utf-8", html.into_bytes()),
            Err(_) => http::Response::text(404, "not found"),
        };
    }
    if req.method == "GET"
        && let Some(rec) = path.strip_prefix("/video/")
    {
        return video(&req, rec);
    }
    if req.method == "GET" && path == "/health" {
        return http::Response::new(200, "application/json", json!({ "strobe": env!("CARGO_PKG_VERSION"), "build": build_id() }).to_string().into_bytes());
    }
    if path != "/mcp" {
        return http::Response::text(404, "not found");
    }
    if req.method != "POST" {
        return http::Response::text(405, "POST only");
    }
    let auth = req.headers.get("authorization").map(String::as_str).unwrap_or("");
    if !http::same(auth.as_bytes(), format!("Bearer {token}").as_bytes()) {
        return http::Response::text(401, "unauthorized");
    }
    if !req.headers.get("content-type").is_some_and(|c| c.starts_with("application/json")) {
        return http::Response::text(415, "application/json only");
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else { return http::Response::text(400, "bad json") };
    match handle(&msg) {
        Some(reply) => http::Response::new(200, "application/json", reply.to_string().into_bytes()),
        None => http::Response::new(202, "application/json", Vec::new()),
    }
}

fn report_html(handle: &str) -> Result<String> {
    // A request's handle reaches the store only as an exact stored id: never a folder anywhere on the
    // disk, never a prefix.
    let dir = super::open::stored(handle).ok_or_else(|| Error::usage("not found"))?;
    let experiment = store::is_experiment(&dir);
    let (view, mut data) = if experiment { ("experiment", store::read_json(&dir.join("result.json"))?) } else { ("recording", store::read_json(&dir.join("meta.json"))?) };
    if !experiment {
        super::report::recording_display(&dir, &mut data);
    }
    super::report::attach_videos(&mut data, (!experiment).then_some(dir.as_path()), &super::report::Videos::Daemon)?;
    let html = super::report::html(view, &data);
    // Looked at: marked used, so a report viewed every day is not pruned (only once it was found).
    store::used(&dir);
    Ok(html)
}

/// `GET /video/<rec>`: a recording's video, with byte ranges (a player seeks through them).
fn video(req: &http::Request, rec: &str) -> http::Response {
    let file = super::open::stored(rec).filter(|d| !store::is_experiment(d)).and_then(|d| {
        let j = store::read_json(&d.join("video.json")).ok()?;
        let name = j["file"].as_str().filter(|n| matches!(*n, "video.mp4" | "video.webm"))?.to_string();
        Some(d.join(name))
    });
    let Some((file, len)) = file.and_then(|f| Some((f.clone(), std::fs::metadata(&f).ok().filter(|m| m.is_file())?.len()))) else { return http::Response::text(404, "not found") };
    if let Some(d) = file.parent() {
        store::used(d);
    }
    let kind = if file.extension().is_some_and(|e| e == "webm") { "video/webm" } else { "video/mp4" };
    // The bytes are read from the file as they are sent (`Response::file`), never held whole.
    let body = |status: u16, a: u64, n: u64| http::Response { file: Some((file.clone(), a, n)), ..http::Response::new(status, kind, Vec::new()) };
    // `bytes=a-b`, `bytes=a-`, `bytes=-n`: one range.
    let range = req.headers.get("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split_once('-')).and_then(|(a, b)| match (a.trim().parse::<u64>().ok(), b.trim().parse::<u64>().ok()) {
        (Some(a), Some(b)) => Some((a, b.min(len.saturating_sub(1)))),
        (Some(a), None) => Some((a, len.saturating_sub(1))),
        (None, Some(n)) => Some((len.saturating_sub(n), len.saturating_sub(1))),
        (None, None) => None,
    });
    match range {
        Some((a, b)) if a <= b && b < len => {
            let mut r = body(206, a, b - a + 1);
            r.headers.push(("Content-Range", format!("bytes {a}-{b}/{len}")));
            r.headers.push(("Accept-Ranges", "bytes".into()));
            r
        }
        Some(_) => {
            let mut r = http::Response::text(416, "range not satisfiable");
            r.headers.push(("Content-Range", format!("bytes */{len}")));
            r
        }
        None => {
            let mut r = body(200, 0, len);
            r.headers.push(("Accept-Ranges", "bytes".into()));
            r
        }
    }
}

pub use crate::host::build::{build_id, file_build};

pub fn file_id(path: &std::path::Path) -> String {
    use sha2::Digest;
    std::fs::read(path).map(|b| sha2::Sha256::digest(b).iter().take(8).map(|x| format!("{x:02x}")).collect()).unwrap_or_default()
}

/// The running daemon's build (`/health`), when it answers; empty from builds before it said.
pub fn daemon_build() -> Option<String> {
    use std::io::Read;
    let port = port();
    let mut s = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(500)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(s, "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").ok()?;
    let mut text = String::new();
    let _ = s.read_to_string(&mut text);
    let body = text.split_once("\r\n\r\n")?.1;
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    Some(v["build"].as_str().unwrap_or("").to_string())
}

/// Is a daemon answering on this device?
pub fn running() -> bool {
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port())), Duration::from_millis(500)).is_ok()
}
