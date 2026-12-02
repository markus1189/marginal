mod app;
mod blocks;
mod editor;
mod format;
mod help;
mod highlight;
mod plain;
mod table;
mod ui;
mod wrap;

use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use app::{App, Exit, Mode, Overlay};
use blocks::Kind;
use format::Format;

const USAGE: &str = "usage: marginal [--dump-blocks] [--raw] [--result[=]PATH] \
                     [--label[=]NAME] [--format[=]NAME] [--] FILE";

struct Args {
    file: String,
    result: Option<String>,
    label: Option<String>,
    /// `None` means "ask the extension", resolved once in `main` so the dump
    /// and the TUI cannot answer it differently.
    format: Option<Format>,
    dump: bool,
    pretty: bool,
}

/// `std::env::args()` panics on a non-UTF-8 argument (exit 101, where the contract is 0, 1 or 2). Linux filenames are arbitrary bytes, so a shell glob can produce one.
fn argv_utf8(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Vec<String>, String> {
    args.map(|a| {
        a.into_string()
            .map_err(|bad| format!("argument is not valid UTF-8: {}", bad.to_string_lossy()))
    })
    .collect()
}

/// A flag never takes another flag as its value: `--result --label o.json` must be
/// an error, not a file named `--label`. `flag=value` takes anything verbatim, which
/// is the spelling for a value that starts with a dash, such as a label `-WIP`.
fn value(next: Option<String>, flag: &str, needs: &str) -> Result<String, String> {
    match next {
        None => Err(format!("{flag} needs {needs}")),
        Some(v) if v.starts_with('-') => Err(format!(
            "{flag} needs {needs}, not {v} (write {flag}={v} to mean it)"
        )),
        Some(v) => Ok(v),
    }
}

/// `Ok(None)` means help was asked for. Argv is a parameter so the tests walk the same
/// path as `main`. Decoding happens before any flag is read, so an undecodable argument
/// is an error even alongside `--help`.
fn parse_args(argv: impl Iterator<Item = std::ffi::OsString>) -> Result<Option<Args>, String> {
    parse_argv(argv_utf8(argv)?)
}

/// A closed set of values, so a typo is refused here. An unknown name would otherwise
/// open the file with the wrong backend, quietly.
fn named_format(name: &str) -> Result<Format, String> {
    Format::from_name(name).ok_or_else(|| {
        format!(
            "unknown format: {name} (known: {})",
            format::NAMES.join(", ")
        )
    })
}

fn parse_argv(argv: Vec<String>) -> Result<Option<Args>, String> {
    let mut file = None;
    let mut result = None;
    let mut label = None;
    let mut format = None;
    let mut dump = false;
    let mut pretty = true;
    // `--` ends the flags; only the first one counts. An `=` after a flag that takes no
    // value is still an unknown flag.
    let mut ended = false;
    let mut it = argv.into_iter();
    let mut operand = |a: String| match file.replace(a) {
        None => Ok(()),
        Some(first) => Err(format!(
            "one FILE only, got {first} and {}",
            file.as_deref().unwrap_or_default()
        )),
    };
    while let Some(a) = it.next() {
        if ended {
            operand(a)?;
            continue;
        }
        match a.as_str() {
            "--" => ended = true,
            "--dump-blocks" => dump = true,
            "--raw" => pretty = false,
            "--result" => result = Some(value(it.next(), "--result", "a path")?),
            "--label" => label = Some(value(it.next(), "--label", "a name")?),
            "--format" => format = Some(named_format(&value(it.next(), "--format", "a name")?)?),
            "-h" | "--help" => return Ok(None),
            _ => {
                if let Some(v) = a.strip_prefix("--result=") {
                    result = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--label=") {
                    label = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--format=") {
                    format = Some(named_format(v)?);
                } else if a.starts_with('-') {
                    return Err(format!("unknown flag: {a}"));
                } else {
                    operand(a)?;
                }
            }
        }
    }
    Ok(Some(Args {
        file: file.ok_or("no input file")?,
        result,
        label,
        format,
        dump,
        pretty,
    }))
}

/// The file `fs::write` would touch: `path`, or the far end of its symlink chain. Only the
/// last component is followed. A cycle exhausts the 40-hop cap and `preflight`'s open
/// reports it as `ELOOP`.
fn write_target(path: &std::path::Path) -> std::path::PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        // Not a symlink (or unreadable): this is the end of the chain.
        let Ok(link) = std::fs::read_link(&p) else {
            break;
        };
        p = match p.parent() {
            Some(dir) if link.is_relative() => dir.join(link),
            _ => link,
        };
    }
    p
}

/// Can `path` be written? Asked before the session, so an unwritable `--result` fails now
/// rather than after the review is done.
///
/// Creates and removes nothing at `path`, so a dangling symlink stays dangling. The directory
/// is probed with a file of our own, because `write_atomic` renames a temporary file beside
/// the target.
fn preflight(path: &str) -> io::Result<()> {
    let target = write_target(std::path::Path::new(path));

    let absent = match std::fs::OpenOptions::new().write(true).open(&target) {
        Ok(_) => None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(e),
        Err(e) => return Err(e),
    };

    let Some(dir) = containing_dir(&target) else {
        return Err(absent.unwrap_or_else(|| io::Error::other("names no file")));
    };
    // Pid and clock: unique against every other process and against a probe an
    // earlier run was killed before removing.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let probe = dir.join(format!(
        ".marginal-preflight-{}-{stamp}",
        std::process::id()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// The directory a file at `target` lives in — `.` for a bare name — or `None`
/// when `target` names no file at all (`""`, `/`, `..`).
fn containing_dir(target: &std::path::Path) -> Option<&std::path::Path> {
    target.file_name()?;
    let dir = target.parent()?;
    Some(if dir.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        dir
    })
}

/// Replace the file `path` resolves to with `contents`, all or nothing.
///
/// `fs::write` truncates before it writes, so a kill or full disk mid-write leaves a torn result
/// that a launcher would read as a verdict. Renaming a temporary file over the far end of the
/// symlink chain leaves a reader the old file or the new one, and keeps the links.
fn write_atomic(path: &str, contents: &str) -> io::Result<()> {
    use io::Write as _;
    let target = write_target(std::path::Path::new(path));
    let (Some(dir), Some(name)) = (containing_dir(&target), target.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "names no file"));
    };
    let tmp = dir.join(format!(
        ".{}.marginal-{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let create = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
    };
    let write = || -> io::Result<()> {
        // The name carries this pid, so one already there is a leftover from a killed process.
        let mut f = match create() {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&tmp)?;
                create()?
            }
            f => f?,
        };
        if let Ok(meta) = std::fs::metadata(&target) {
            f.set_permissions(meta.permissions())?;
        }
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    };
    let written = write();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `final` separates a verdict from a snapshot: only the write after the human quits says `true`.
/// The rest keep the annotations on disk if the session is killed outright.
#[derive(serde::Serialize)]
struct Saved {
    #[serde(flatten)]
    outcome: app::Outcome,
    #[serde(rename = "final")]
    done: bool,
}

fn result_json(app: &App, done: bool) -> String {
    let saved = Saved {
        outcome: app.result(),
        done,
    };
    serde_json::to_string_pretty(&saved).expect("an Outcome always serialises")
}

/// Keeps the result file in step with the annotations. Writes only when the snapshot changed,
/// so an untouched session leaves no file.
struct Autosave<'a> {
    path: Option<&'a str>,
    last: String,
}

impl<'a> Autosave<'a> {
    fn new(app: &App, path: Option<&'a str>) -> Self {
        let last = path.map_or_else(String::new, |_| result_json(app, false));
        Self { path, last }
    }

    fn after_event(&mut self, app: &mut App) {
        let Some(path) = self.path else { return };
        let now = result_json(app, false);
        if now == self.last {
            return;
        }
        // Not fatal: `finish` retries, and stdout is the rescue if that fails too.
        match write_atomic(path, &now) {
            Ok(()) => self.last = now,
            Err(e) => app.status = format!("autosave failed: {e}"),
        }
    }
}

/// Would writing the result to `result` overwrite the document under review?
///
/// Compared by device and inode of the file the write would land on, so a hard link, a `./`
/// spelling or a symlink to the document is caught. A target that does not exist yet cannot
/// be the document. Anything this cannot stat is left for `preflight` to report.
#[cfg(unix)]
fn clobbers_input(input: &str, result: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let target = write_target(std::path::Path::new(result));
    match (std::fs::metadata(input), std::fs::metadata(target)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Elsewhere there is no inode to ask, so the canonical paths stand in: a hard
/// link gets through there, a symlink and a second spelling do not.
#[cfg(not(unix))]
fn clobbers_input(input: &str, result: &str) -> bool {
    let target = write_target(std::path::Path::new(result));
    match (std::fs::canonicalize(input), std::fs::canonicalize(target)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("marginal: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let src = match std::fs::read_to_string(&args.file) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("marginal: cannot read {}: {e}", args.file);
            return ExitCode::from(2);
        }
    };

    // One decision, made before either consumer, so `--dump-blocks` cannot
    // report a parse the TUI would not have used.
    let format = args.format.unwrap_or_else(|| Format::of_path(&args.file));

    if args.dump {
        use io::Write;
        let stdout = io::stdout();
        let mut out = stdout.lock();
        for b in format.parse(&src) {
            let level = match b.kind {
                Kind::Heading { level, .. } => format!("  level={level}"),
                Kind::ListItem { depth } if depth > 0 => format!("  level={depth}"),
                _ => String::new(),
            };
            // A closed pipe (`| head`) is a normal way to end, not a panic.
            if writeln!(
                out,
                "{:>3}  {:<12} L{}-{}{}",
                b.id,
                b.kind.label(),
                b.start(),
                b.end(),
                level
            )
            .is_err()
            {
                return ExitCode::SUCCESS;
            }
        }
        return ExitCode::SUCCESS;
    }

    if let Some(path) = &args.result {
        if clobbers_input(&args.file, path) {
            eprintln!(
                "marginal: --result {path} is the file under review; \
                 the review would overwrite it"
            );
            return ExitCode::from(2);
        }
        if let Err(e) = preflight(path) {
            eprintln!("marginal: cannot write {path}: {e}");
            return ExitCode::from(2);
        }
    }

    let mut app = App::open(args.file.clone(), &src, format);
    app = app.with_label(args.label);
    app.pretty = args.pretty;
    let end = match run(&mut app, args.result.as_deref()) {
        Ok(end) => end,
        Err(e) => {
            eprintln!("marginal: {e}");
            return ExitCode::from(2);
        }
    };

    // `finish` is the last thing standing between the annotations and the void: a panic in
    // it exits 2 with the autosave on disk, not 101.
    let (feedback, code) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        finish(&app, args.result.as_deref(), &end)
    }))
    .unwrap_or_else(|_| (String::new(), 2));
    if !feedback.is_empty() {
        // Not `print!`: it panics when stdout is gone, and after a hangup it is.
        use io::Write as _;
        let mut out = io::stdout();
        let _ = out.write_all(feedback.as_bytes());
        let _ = out.flush();
    }
    ExitCode::from(code)
}

/// A stderr line that cannot panic: `eprintln!` does, once the terminal has hung up.
fn say(msg: &str) {
    use io::Write as _;
    let _ = writeln!(io::stderr(), "marginal: {msg}");
}

/// Writes the result file if one was asked for, then returns what belongs on stdout and the
/// exit code instead of printing them. Returning is the point: a failed write must still hand
/// back the markdown, the only copy of the annotations.
///
/// Every ending comes through here. Only a quit is the human's verdict (`final: true`, exit
/// 0 or 1); every other ending writes `final: false` and exits 2.
fn finish(app: &App, result: Option<&str>, end: &End) -> (String, u8) {
    if matches!(end, End::Aborted) {
        return (String::new(), abandon(result));
    }
    let mut failed = false;
    if let Some(path) = result {
        if let Err(e) = write_atomic(path, &result_json(app, end.is_quit())) {
            say(&format!("cannot write {path}: {e}"));
            failed = true;
        }
    }
    if let Some(why) = end.reason() {
        say(&format!("session ended early: {why}"));
    }

    let feedback = app.feedback_markdown();
    let code = if failed || !end.is_quit() {
        2
    } else {
        u8::from(!app.annotations.is_empty())
    };
    (feedback, code)
}

/// The ending for `Q`. Removes the autosave: no file is the "no verdict" contract, and an
/// empty `final: true` would read as approval.
fn abandon(result: Option<&str>) -> u8 {
    if let Some(path) = result {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => say(&format!("aborted, but cannot remove {path}: {e}")),
        }
    }
    say("aborted: nothing sent");
    2
}

/// How often the loop wakes without input, to notice a signal or a terminal that has gone.
const TICK: Duration = Duration::from_millis(200);

#[derive(Debug)]
enum End {
    Quit,
    /// `Q`: the human's own, and deliberately not a verdict.
    Aborted,
    Signal(usize),
    Failed(io::Error),
    Panicked,
}

impl End {
    const fn is_quit(&self) -> bool {
        matches!(self, Self::Quit)
    }

    fn reason(&self) -> Option<String> {
        match self {
            Self::Quit | Self::Aborted => None,
            Self::Signal(n) => Some(format!("stopped by {}", signal_name(*n))),
            Self::Failed(e) => Some(format!("terminal failed: {e}")),
            Self::Panicked => Some("internal error (panic)".into()),
        }
    }
}

/// The signals that end a session through `finish` instead of killing it with
/// the review in memory. SIGINT is here although raw mode turns `C-c` into a
/// key, because `kill -INT` and a parent's process-group interrupt still send it.
#[cfg(unix)]
const STOP_SIGNALS: [i32; 3] = [
    signal_hook::consts::SIGTERM,
    signal_hook::consts::SIGHUP,
    signal_hook::consts::SIGINT,
];
#[cfg(not(unix))]
const STOP_SIGNALS: [i32; 2] = [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT];

fn signal_name(n: usize) -> String {
    use signal_hook::consts::{SIGINT, SIGTERM};
    match i32::try_from(n) {
        Ok(SIGTERM) => "SIGTERM".into(),
        Ok(SIGINT) => "SIGINT".into(),
        #[cfg(unix)]
        Ok(signal_hook::consts::SIGHUP) => "SIGHUP".into(),
        _ => format!("signal {n}"),
    }
}

/// Records a stop signal in `stop` instead of letting its default action kill the process,
/// which would lose the annotations and leave the terminal raw. The handler only stores an
/// atomic, the one thing a signal handler can soundly do; the loop reads it every `TICK`.
fn catch_stop_signals(stop: &Arc<AtomicUsize>) -> io::Result<()> {
    for sig in STOP_SIGNALS {
        let n = usize::try_from(sig).map_err(io::Error::other)?;
        signal_hook::flag::register_usize(sig, Arc::clone(stop), n)?;
    }
    Ok(())
}

/// What the session loop needs from a terminal. A trait so the loop runs headless under `cargo test`.
trait Screen {
    fn draw(&mut self, app: &mut App) -> io::Result<()>;
    fn next(&mut self, wait: Duration) -> io::Result<Option<Event>>;
    fn alive(&self) -> bool;
}

/// The session: draw, wait, act, until something ends it. Every way out is an `End` for
/// `finish`; nothing returns early with the review in memory.
///
/// A panic inside is caught as `End::Panicked`. `AssertUnwindSafe` is sound: only the annotation
/// list is read afterwards, and it is already on disk.
fn run_loop(
    app: &mut App,
    screen: &mut impl Screen,
    stop: &AtomicUsize,
    save: &mut Autosave,
) -> End {
    let session = std::panic::AssertUnwindSafe(|| {
        let mut dirty = true;
        loop {
            let sig = stop.load(Ordering::Relaxed);
            if sig != 0 {
                return End::Signal(sig);
            }
            if dirty {
                if let Err(e) = screen.draw(app) {
                    return End::Failed(e);
                }
                dirty = false;
            }
            match screen.next(TICK) {
                Ok(Some(ev)) => {
                    handle_event(app, ev);
                    save.after_event(app);
                    dirty = true;
                }
                Ok(None) if screen.alive() => {}
                Ok(None) => return End::Failed(io::Error::other("the terminal went away")),
                Err(e) => return End::Failed(e),
            }
            match app.exit {
                Exit::Running { .. } => {}
                Exit::Quit => return End::Quit,
                Exit::Abort => return End::Aborted,
            }
        }
    });
    std::panic::catch_unwind(session).unwrap_or(End::Panicked)
}

fn run(app: &mut App, result: Option<&str>) -> io::Result<End> {
    if !io::IsTerminal::is_terminal(&io::stdout()) {
        return Err(io::Error::other(
            "stdout is not a terminal (run under a real tty, or use --dump-blocks)",
        ));
    }
    let stop = Arc::new(AtomicUsize::new(0));
    catch_stop_signals(&stop)?;
    let mut tty = Tty::open()?;
    let mut save = Autosave::new(app, result);
    let end = run_loop(app, &mut tty, &stop, &mut save);
    // Restored before `finish` prints, so its output lands on the normal screen.
    drop(tty);
    Ok(end)
}

/// The real terminal: raw mode, the alternate screen and bracketed paste, for as long as this
/// value lives, however the session ends.
///
/// Bracketed paste: without it the first newline in a paste is an Enter that commits the
/// comment, and the rest runs as Normal-mode keys (`x` removes an annotation).
///
/// Set up by hand, not with `ratatui::init`, whose teardown `eprintln!`s (see `say`). The
/// `Terminal` is never dropped: its `Drop` only shows the cursor, which `restore_tty` does.
struct Tty {
    terminal: std::mem::ManuallyDrop<ratatui::DefaultTerminal>,
    scroll: app::Anchor,
    events: mpsc::Receiver<io::Result<Event>>,
}

/// Undoes everything `Tty::open` did, ignoring every error: this runs on a dying terminal as often as a live one.
fn restore_tty() {
    use crossterm::{cursor::Show, event::DisableBracketedPaste, terminal::LeaveAlternateScreen};
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = crossterm::execute!(
        io::stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    );
}

impl Tty {
    fn open() -> io::Result<Self> {
        use crossterm::{event::EnableBracketedPaste, terminal::EnterAlternateScreen};
        // Restore before the default hook prints, so a panic message lands on the normal screen.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_tty();
            hook(info);
        }));
        let setup = || {
            crossterm::terminal::enable_raw_mode()?;
            crossterm::execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
            ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))
        };
        let terminal = setup().inspect_err(|_| restore_tty())?;
        Ok(Self {
            terminal: std::mem::ManuallyDrop::new(terminal),
            scroll: app::Anchor::default(),
            events: spawn_reader(),
        })
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        restore_tty();
    }
}

/// Terminal events, read on a thread of their own and handed over a channel.
///
/// Not `event::poll` on the main thread: crossterm's unix reader never returns once the terminal
/// has hung up. It spins on `Ok(0)` or `EIO` with no timeout (measured: one core, indefinitely,
/// with SIGHUP ignored). Here the main thread waits with a timeout, so it can notice the hangup;
/// the spinning reader dies with the process.
fn spawn_reader() -> mpsc::Receiver<io::Result<Event>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || loop {
        let ev = event::read();
        let failed = ev.is_err();
        if tx.send(ev).is_err() || failed {
            return;
        }
    });
    rx
}

impl Screen for Tty {
    fn draw(&mut self, app: &mut App) -> io::Result<()> {
        let scroll = &mut self.scroll;
        self.terminal.draw(|f| ui::draw(f, app, scroll)).map(|_| ())
    }

    fn next(&mut self, wait: Duration) -> io::Result<Option<Event>> {
        match self.events.recv_timeout(wait) {
            Ok(ev) => ev.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("the terminal event reader stopped"))
            }
        }
    }

    /// `isatty` (`TCGETS`) fails with `EIO` once the terminal has hung up, whether or not a SIGHUP reached us.
    fn alive(&self) -> bool {
        io::IsTerminal::is_terminal(&io::stdout())
    }
}

/// One terminal event. Key releases and repeats, focus, mouse and resize carry
/// nothing to act on — a resize is picked up by the redraw every event causes.
fn handle_event(app: &mut App, ev: Event) {
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => handle_key(app, k),
        Event::Paste(s) => handle_paste(app, &s),
        _ => {}
    }
}

/// Text for the comment editor only. Elsewhere it is dropped with a status line, never replayed as keys.
fn handle_paste(app: &mut App, s: &str) {
    match &app.mode {
        Mode::Input(_) => app.editor.paste(s),
        Mode::Normal => app.status = "paste ignored".into(),
    }
}

fn handle_key(app: &mut App, k: KeyEvent) {
    let code = k.code;
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    // Modifiers are tested as a set, so an unbound chord never reaches its unmodified key. SHIFT
    // is not a chord: crossterm sets it on every uppercase char. A denylist of ALT and CONTROL let
    // SUPER through. CONTROL keeps its meaning with other modifiers, since `Esc` then `C-c` is CONTROL|ALT.
    let unbound = !ctrl && !(k.modifiers - KeyModifiers::SHIFT).is_empty();
    let abort_armed = app.exit == Exit::Running { armed: true };
    if abort_armed {
        app.exit = Exit::Running { armed: false };
    }

    match &app.mode {
        Mode::Input(_) => {
            let e = &mut app.editor;
            match code {
                KeyCode::Enter => app.commit_comment(),
                // Raw mode delivers C-c as a key, not a signal. Unbound, it
                // does nothing at all — so bind it to the obvious thing.
                KeyCode::Esc => app.cancel_input(),
                KeyCode::Char('c') if ctrl => app.cancel_input(),

                KeyCode::Char('j') if ctrl => e.newline(),

                KeyCode::Char('a') if ctrl => e.home(),
                KeyCode::Char('e') if ctrl => e.end(),
                KeyCode::Char('b') if ctrl => e.left(),
                KeyCode::Char('f') if ctrl => e.right(),
                KeyCode::Char('d') if ctrl => e.delete_forward(),
                KeyCode::Char('k') if ctrl => e.kill_to_end(),
                KeyCode::Char('u') if ctrl => e.kill_to_start(),
                KeyCode::Char('w') if ctrl => e.kill_word_back_ws(),
                KeyCode::Char('h') if ctrl => e.backspace(),
                KeyCode::Char('p') if ctrl => e.history_prev(),
                KeyCode::Char('n') if ctrl => e.history_next(),

                KeyCode::Char('b') if alt => e.word_left(),
                KeyCode::Char('f') if alt => e.word_right(),
                KeyCode::Char('d') if alt => e.kill_word_forward(),
                KeyCode::Backspace if alt => e.kill_word_back(),

                KeyCode::Backspace => e.backspace(),
                KeyCode::Delete => e.delete_forward(),
                KeyCode::Left => e.left(),
                KeyCode::Right => e.right(),
                KeyCode::Home => e.home(),
                KeyCode::End => e.end(),
                // Up and Down move a row and reach the history only from the first or last one.
                // `C-p` and `C-n` are always history: Up used to swap a multi-line draft for an older comment.
                KeyCode::Up => {
                    if !e.up() {
                        e.history_prev();
                    }
                }
                KeyCode::Down => {
                    if !e.down() {
                        e.history_next();
                    }
                }

                // Modifier chords we do not bind are not text. SHIFT stays allowed, or no capital could be typed.
                KeyCode::Char(c) if !ctrl && !unbound => e.insert(c),
                _ => {}
            }
        }
        // Emergency exit. Raw mode delivers C-c as a keystroke, not SIGINT, so this is the only
        // way out. It must sit ahead of the ALT guard below: `Esc` then `C-c` arrives as CONTROL|ALT.
        Mode::Normal if ctrl && code == KeyCode::Char('c') => app.exit = Exit::Quit,
        // Normal mode binds no ALT chord, and the arms below match `code` alone, so without this
        // guard `M-x` would reach plain `x`.
        Mode::Normal if unbound => {}
        // The peek overlay swallows keys: j/k scroll it rather than the cursor underneath.
        Mode::Normal if matches!(app.overlay, Overlay::Peek { .. }) => match code {
            KeyCode::Char('z' | 'q') | KeyCode::Esc if !ctrl => app.toggle_peek(),
            KeyCode::Char('j') | KeyCode::Down if !ctrl => app.scroll_peek(1),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => app.scroll_peek(-1),
            _ => {}
        },
        // Like peek, the help overlay swallows every key but its own: a key acting underneath it
        // would act on something the reader cannot see.
        Mode::Normal if matches!(app.overlay, Overlay::Help { .. }) => match code {
            KeyCode::Char('?' | 'q') | KeyCode::Esc if !ctrl => app.toggle_help(),
            KeyCode::Char('j') | KeyCode::Down if !ctrl => app.scroll_help(1),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => app.scroll_help(-1),
            _ => {}
        },
        // Paging. C-f/C-b keep two lines of overlap, as vim does.
        Mode::Normal if ctrl => match code {
            KeyCode::Char('d') => app.page(1, true),
            KeyCode::Char('u') => app.page(-1, true),
            KeyCode::Char('f') => app.page(1, false),
            KeyCode::Char('b') => app.page(-1, false),
            // Display-row motion: `j`/`k` step a source line, which can wrap to thousands of rows.
            // Not `gj`/`gk`, since `g` is already first line.
            KeyCode::Char('n') => app.move_row(1),
            KeyCode::Char('p') => app.move_row(-1),
            _ => {}
        },
        Mode::Normal => match code {
            KeyCode::PageDown => app.page(1, false),
            KeyCode::PageUp => app.page(-1, false),
            KeyCode::Char('q') => app.exit = Exit::Quit,
            KeyCode::Char('Q') => app.request_abort(abort_armed),
            KeyCode::Char('j') | KeyCode::Down => app.move_line(1),
            KeyCode::Char('k') | KeyCode::Up => app.move_line(-1),
            KeyCode::Char('h') | KeyCode::Left => app.move_char(-1),
            KeyCode::Char('l') | KeyCode::Right => app.move_char(1),
            KeyCode::Char('J') => app.move_block(1),
            KeyCode::Char('K') => app.move_block(-1),
            // Reaches a code span or link past the right edge without panning the viewport.
            KeyCode::Char('w') => app.move_inline(1),
            KeyCode::Char('b') => app.move_inline(-1),
            KeyCode::Char('0') | KeyCode::Home => app.goto_line_start(),
            KeyCode::End => app.goto_line_end(),
            KeyCode::Char('g') => app.goto_first(),
            KeyCode::Char('G') => app.goto_last(),
            KeyCode::Char('v') => app.toggle_blocks(),
            KeyCode::Char('V') => app.toggle_lines(),
            KeyCode::Char('+' | '=') => app.expand(),
            KeyCode::Char('-' | '_') => app.contract(),
            KeyCode::Char('P') => app.toggle_pretty(),
            KeyCode::Char('z') => app.toggle_peek(),
            // `c` is kept beside Enter for muscle memory.
            KeyCode::Enter | KeyCode::Char('c') => app.begin_comment(),
            KeyCode::Char('C') => app.begin_general(),
            KeyCode::Char('y') => app.place("yes"),
            KeyCode::Char('n') => app.place("no"),
            KeyCode::Char('.') => app.repeat(),
            KeyCode::Char('x') => app.remove_at_cursor(),
            // Edit in place: the line's annotation, or the newest general one.
            KeyCode::Char('e') => app.edit_at_cursor(),
            KeyCode::Char('E') => app.edit_general(),
            // `]`/`[` rather than `n`/`N`: vim uses brackets for hunks, and `n` is `no`.
            KeyCode::Char(']') => app.goto_mark(1),
            KeyCode::Char('[') => app.goto_mark(-1),
            // Own pair, so a long numbered plan cannot bury the questions. `$` costs end-of-line here; `End` remains.
            KeyCode::Char('$') => app.goto_step(1),
            KeyCode::Char('#') => app.goto_step(-1),
            KeyCode::Char('?') => app.toggle_help(),
            KeyCode::Esc => app.clear_selection(),
            _ => {}
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Sel, Target};

    fn tmp(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("marginal-{}-{name}", std::process::id()));
        p
    }

    /// Empty and private to one test: several tests assert that no stray file appears.
    fn scratch(name: &str) -> std::path::PathBuf {
        let d = tmp(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn preflight_rejects_an_unwritable_path_without_leaving_a_file() {
        let bad = tmp("no-such-dir/out.json");
        assert!(
            preflight(bad.to_str().unwrap()).is_err(),
            "accepted {bad:?}"
        );

        let good = tmp("out.json");
        let _ = std::fs::remove_file(&good);
        assert!(preflight(good.to_str().unwrap()).is_ok());
        assert!(
            !good.exists(),
            "pre-flight left a file behind, so its absence no longer means the TUI never ran"
        );

        // An existing result file is checked for writability, not emptied.
        std::fs::write(&good, "keep").unwrap();
        assert!(preflight(good.to_str().unwrap()).is_ok());
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "keep");
        let _ = std::fs::remove_file(&good);

        // An empty result path is refused as well.
        assert!(preflight("").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preflight_asks_through_a_symlink_without_replacing_it() {
        let dir = scratch("symlink");
        let link = dir.join("out.json");
        let target = dir.join("shared.json");
        let at = |p: &std::path::Path| preflight(p.to_str().unwrap());

        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(at(&link).is_ok(), "refused a writable indirection");
        assert!(link.is_symlink(), "pre-flight deleted the symlink itself");
        assert!(
            !target.exists(),
            "pre-flight created the file the link points at"
        );

        std::fs::write(&target, "keep").unwrap();
        assert!(at(&link).is_ok());
        assert!(
            link.is_symlink(),
            "pre-flight replaced the link with a file"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        let chained = dir.join("chain.json");
        std::os::unix::fs::symlink("out.json", &chained).unwrap();
        assert!(at(&chained).is_ok());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        let nowhere = dir.join("nowhere.json");
        std::os::unix::fs::symlink(dir.join("no-such-dir/x.json"), &nowhere).unwrap();
        assert!(at(&nowhere).is_err(), "accepted a link into a missing dir");
        assert!(nowhere.is_symlink());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The property is absolute, not statistical.
    #[test]
    fn preflight_destroys_no_file_it_did_not_create() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        const PRECIOUS: &str = "the other process's data";
        let dir = scratch("race");
        let path = dir.join("out.json");
        let arg = path.to_str().unwrap().to_string();

        let stop = Arc::new(AtomicBool::new(false));
        let flight = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = preflight(&arg);
                }
            })
        };

        let (mut destroyed, mut truncated) = (0, 0);
        for _ in 0..2000 {
            std::fs::write(&path, PRECIOUS).unwrap();
            match std::fs::read_to_string(&path) {
                Err(_) => destroyed += 1,
                Ok(s) if s != PRECIOUS => truncated += 1,
                Ok(_) => {}
            }
            let _ = std::fs::remove_file(&path);
        }
        stop.store(true, Ordering::Relaxed);
        flight.join().unwrap();

        assert_eq!(
            (destroyed, truncated),
            (0, 0),
            "pre-flight unlinked another writer's result file"
        );
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "pre-flight left a file behind: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_result_path_that_is_the_input_file_is_refused() {
        let dir = scratch("clobber");
        let doc = dir.join("victim.md");
        std::fs::write(&doc, "# keep me\n").unwrap();
        let s = |p: &std::path::Path| p.to_str().unwrap().to_string();
        let input = s(&doc);

        let dotted = format!("{}/./victim.md", s(&dir));
        let sym = dir.join("link.json");
        std::os::unix::fs::symlink(&doc, &sym).unwrap();
        let hard = dir.join("hard.json");
        std::fs::hard_link(&doc, &hard).unwrap();
        for same in [input.clone(), dotted, s(&sym), s(&hard)] {
            assert!(clobbers_input(&input, &same), "{same} slipped through");
        }

        let twin = dir.join("twin.md");
        std::fs::write(&twin, "# keep me\n").unwrap();
        assert!(!clobbers_input(&input, &s(&twin)), "a copy is not the file");
        assert!(!clobbers_input(&input, &s(&dir.join("fresh.json"))));
        // A dangling symlink lands on a file that does not exist yet.
        let dangling = dir.join("dangling.json");
        std::os::unix::fs::symlink(dir.join("nothing-yet.json"), &dangling).unwrap();
        assert!(!clobbers_input(&input, &s(&dangling)));

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), "# keep me\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Goes through `parse_args`, not `argv_utf8`. The wiring is what can regress: a call site that
    /// calls `std::env::args()` again would bring the panic back with every decoder test still green.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_argument_reaches_the_parser_as_an_error_not_a_panic() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        let bad = || OsString::from_vec(vec![0xff, b'b', b'a', b'd']);
        let ok = |s: &str| OsString::from(s);

        for case in [
            vec![bad()],
            vec![ok("--label"), bad(), ok("f.md")],
            vec![ok("--result"), ok("o.json"), ok("f.md"), bad()],
            vec![ok("--help"), bad()],
        ] {
            let err = parse_args(case.clone().into_iter())
                .err()
                .unwrap_or_else(|| panic!("{case:?} parsed instead of erroring"));
            assert!(err.contains("not valid UTF-8"), "{case:?}: {err}");
            assert!(err.contains('\u{fffd}'), "{case:?}: {err}");
        }

        // …and a decodable list still parses, so "reject everything" cannot
        // pass this test.
        let a = parse_args([ok("--label"), ok("WIP"), ok("f.md")].into_iter())
            .unwrap()
            .unwrap();
        assert_eq!((a.file.as_str(), a.label.as_deref()), ("f.md", Some("WIP")));
        assert!(parse_args([ok("--help")].into_iter()).unwrap().is_none());
    }

    fn argv(a: &[&str]) -> Result<Option<Args>, String> {
        parse_argv(a.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn a_flag_is_never_swallowed_as_another_flags_value() {
        assert!(argv(&["--result", "--label", "o.json", "f.md"]).is_err());
        assert!(argv(&["--label", "--result", "o.json", "f.md"]).is_err());
        assert!(argv(&["--result", "--raw", "f.md"]).is_err());
        assert!(argv(&["f.md", "--result"]).is_err());

        let a = argv(&["--result", "o.json", "--label", "PLAN.md", "f.md"])
            .unwrap()
            .unwrap();
        assert_eq!(a.result.as_deref(), Some("o.json"));
        assert_eq!(a.label.as_deref(), Some("PLAN.md"));
        assert_eq!(a.file, "f.md");

        // The refusal names the `=` spelling, so the guard is a spelling rule, not a ban.
        let e = argv(&["--label", "-WIP", "f.md"]).err().unwrap();
        assert!(e.contains("--label=-WIP"), "{e}");
    }

    #[test]
    fn format_takes_a_known_name_in_both_spellings_and_nothing_else() {
        let ok = |a: &[&str]| argv(a).unwrap().unwrap();

        assert_eq!(ok(&["f.tex"]).format, None, "unset means ask the extension");
        assert_eq!(
            ok(&["--format", "plain", "f.tex"]).format,
            Some(Format::Plain)
        );
        assert_eq!(
            ok(&["--format=markdown", "f.tex"]).format,
            Some(Format::Markdown)
        );

        // `=` takes its value verbatim, so it reaches `named_format` without the dash guard.
        for bad in [
            vec!["--format", "latex", "f.tex"],
            vec!["--format=latex", "f.tex"],
            vec!["--format=", "f.tex"],
            // Right idea, wrong spelling: the extension, not the format name.
            vec!["--format=md", "f.md"],
        ] {
            let e = argv(&bad).err().unwrap_or_else(|| panic!("{bad:?} parsed"));
            assert!(e.contains("unknown format"), "{bad:?}: {e}");
            assert!(e.contains("markdown, plain"), "{bad:?}: {e}");
        }

        assert!(argv(&["--format", "--raw", "f.md"]).is_err());
        assert!(argv(&["f.md", "--format"]).is_err());
    }

    /// Without `--`, a file whose name starts with a dash cannot be named at all.
    #[test]
    fn a_double_dash_ends_the_flags() {
        let file = |a: &[&str]| argv(a).unwrap().unwrap().file;

        assert_eq!(file(&["--", "-notes.md"]), "-notes.md");
        // Past the marker, a flag is a filename — including `-h`, which would
        // otherwise print the usage and exit 0 with nothing read.
        assert_eq!(file(&["--", "-h"]), "-h");
        assert_eq!(file(&["--", "--label"]), "--label");
        // Only the first `--` is the marker; the second is an ordinary operand
        // — so `-- -- f.md` names two files, which is refused like any two.
        assert_eq!(file(&["--", "--"]), "--");
        assert!(argv(&["--", "--", "f.md"]).is_err());
        let a = argv(&["--raw", "--label", "PLAN.md", "--", "-f.md"])
            .unwrap()
            .unwrap();
        assert_eq!(a.file, "-f.md");
        assert_eq!(a.label.as_deref(), Some("PLAN.md"));
        assert!(!a.pretty);

        assert!(argv(&["--"]).is_err());
        // And it is not a value: `--result --` is the mistake the value guard
        // exists to catch, not a request for a file named `--`. Say
        // `--result=--` if that is really what you meant.
        assert!(argv(&["--result", "--", "f.md"]).is_err());
    }

    /// Two operands are refused rather than resolved to the last one: a glob matching two files must not decide which one is reviewed.
    #[test]
    fn a_second_file_is_refused_not_silently_preferred() {
        for bad in [
            &["a.md", "b.md"][..],
            &["--dump-blocks", "a.md", "b.md"],
            &["a.md", "--", "b.md"],
            &["--", "a.md", "b.md"],
            &["a.md", "--raw", "b.md"],
        ] {
            let e = argv(bad).err().unwrap_or_else(|| panic!("{bad:?} parsed"));
            assert!(e.contains("a.md") && e.contains("b.md"), "{bad:?}: {e}");
        }
        assert_eq!(argv(&["--raw", "a.md"]).unwrap().unwrap().file, "a.md");
        assert_eq!(argv(&["--", "a.md"]).unwrap().unwrap().file, "a.md");
    }

    #[test]
    fn a_flag_takes_its_value_after_an_equals_sign_too() {
        let ok = |a: &[&str]| argv(a).unwrap().unwrap();

        let a = ok(&["--result=o.json", "--label=PLAN.md", "f.md"]);
        assert_eq!(a.result.as_deref(), Some("o.json"));
        assert_eq!(a.label.as_deref(), Some("PLAN.md"));
        assert_eq!(a.file, "f.md");

        assert_eq!(ok(&["--label=-WIP", "f.md"]).label.as_deref(), Some("-WIP"));
        assert_eq!(
            ok(&["--label=-- draft --", "f.md"]).label.as_deref(),
            Some("-- draft --")
        );
        assert_eq!(
            ok(&["--result=--label", "f.md"]).result.as_deref(),
            Some("--label")
        );
        assert_eq!(ok(&["--label=a=b", "f.md"]).label.as_deref(), Some("a=b"));
        assert_eq!(ok(&["--label=", "f.md"]).label.as_deref(), Some(""));
        assert_eq!(ok(&["--result=", "f.md"]).result.as_deref(), Some(""));

        for bad in [
            &["--raw=1", "f.md"],
            &["--dump-blocks=1", "f.md"],
            &["--=x", "f.md"],
            &["--help=me", "f.md"],
        ] {
            let e = argv(bad).err().unwrap();
            assert_eq!(e, format!("unknown flag: {}", bad[0]), "{bad:?}");
        }
        assert_eq!(ok(&["a=b.md"]).file, "a=b.md");
        assert_eq!(ok(&["--", "--label=x"]).file, "--label=x");
    }

    const DOC: &str = "# Steps\n\n- one\n- two\n";

    fn key(c: char, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), m)
    }

    #[test]
    fn normal_mode_binds_no_alt_chord() {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('c', KeyModifiers::NONE));
        app.editor.set("keep me");
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.annotations.len(), 1, "setup failed");

        handle_key(&mut app, key('x', KeyModifiers::ALT));
        assert_eq!(app.annotations.len(), 1, "M-x removed an annotation");

        handle_key(&mut app, key('q', KeyModifiers::ALT));
        assert!(matches!(app.exit, Exit::Running { .. }), "M-q quit");

        handle_key(&mut app, key('x', KeyModifiers::NONE));
        assert!(app.annotations.is_empty(), "plain x stopped working");
        handle_key(&mut app, key('q', KeyModifiers::NONE));
        assert_eq!(app.exit, Exit::Quit, "plain q stopped working");
    }

    #[test]
    fn plain_y_and_n_answer_and_their_chords_do_not() {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('n', KeyModifiers::CONTROL));
        handle_key(&mut app, key('n', KeyModifiers::ALT));
        handle_key(&mut app, key('y', KeyModifiers::ALT));
        assert!(app.annotations.is_empty(), "a chord answered");

        handle_key(&mut app, key('y', KeyModifiers::NONE));
        handle_key(&mut app, key('n', KeyModifiers::NONE));
        let texts: Vec<_> = app.annotations.iter().map(|a| a.text.as_str()).collect();
        assert_eq!(texts, ["no"]);
    }

    #[test]
    fn dot_repeats_and_its_alt_chord_does_not() {
        let mut app = annotated();
        handle_key(&mut app, key('J', KeyModifiers::SHIFT));
        handle_key(&mut app, key('.', KeyModifiers::ALT));
        assert_eq!(app.annotations.len(), 1, "M-. repeated");
        handle_key(&mut app, key('.', KeyModifiers::NONE));
        assert_eq!(app.annotations.len(), 2);
        assert_eq!(app.annotations[1].text, "keep me");
    }

    fn annotated() -> App {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('c', KeyModifiers::NONE));
        app.editor.set("keep me");
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.annotations.len(), 1, "setup failed");
        app
    }

    /// `Q` throws away work nothing brings back, so over annotations it needs a second `Q` in a row. Any other key disarms it.
    #[test]
    fn abort_needs_a_second_q_in_a_row_once_something_is_annotated() {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('Q', KeyModifiers::SHIFT));
        assert!(app.exit == Exit::Abort, "nothing to lose, so no question");

        let mut app = annotated();
        handle_key(&mut app, key('Q', KeyModifiers::SHIFT));
        assert!(
            matches!(app.exit, Exit::Running { .. }),
            "the first Q discarded annotations"
        );
        assert!(app.status.contains("Q again"), "{}", app.status);
        handle_key(&mut app, key('j', KeyModifiers::NONE));
        handle_key(&mut app, key('Q', KeyModifiers::SHIFT));
        assert!(
            matches!(app.exit, Exit::Running { .. }),
            "a key in between must disarm it"
        );
        handle_key(&mut app, key('Q', KeyModifiers::SHIFT));
        assert_eq!(app.exit, Exit::Abort);
    }

    #[test]
    fn an_abort_removes_the_autosave_and_prints_nothing() {
        let out = scratch("abort").join("out.json");
        let path = out.to_str().unwrap();
        let mut app = annotated();
        let mut save = Autosave::new(&App::open("t.md".into(), DOC, Format::Markdown), Some(path));
        save.after_event(&mut app);
        assert!(out.exists(), "setup: the autosave wrote nothing");

        let (feedback, code) = finish(&app, Some(path), &End::Aborted);
        assert_eq!((feedback.as_str(), code), ("", 2));
        assert!(!out.exists(), "the snapshot survived the abort");

        // Nothing saved yet is not an error.
        assert_eq!(finish(&app, Some(path), &End::Aborted).1, 2);
    }

    fn peeking() -> App {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('z', KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::Peek { .. }), "setup failed");
        app.geometry.peek_rows = 10;
        app
    }

    /// Sweeps all 64 modifier combinations: `Esc` then `C-c` arrives as CONTROL|ALT, and the exit must survive it.
    #[test]
    fn the_emergency_exit_survives_every_modifier_in_every_mode() {
        for bits in 0..64u8 {
            let m = KeyModifiers::from_bits_truncate(bits);
            if !m.contains(KeyModifiers::CONTROL) {
                continue;
            }

            let mut app = App::open("t.md".into(), DOC, Format::Markdown);
            handle_key(&mut app, key('c', m));
            assert_eq!(
                app.exit,
                Exit::Quit,
                "normal mode: C-c with {m:?} did not quit"
            );

            let mut app = peeking();
            handle_key(&mut app, key('c', m));
            assert_eq!(
                app.exit,
                Exit::Quit,
                "peek overlay: C-c with {m:?} did not quit"
            );

            // In Input mode C-c cancels rather than quits.
            let mut app = App::open("t.md".into(), DOC, Format::Markdown);
            handle_key(&mut app, key('c', KeyModifiers::NONE));
            assert_eq!(app.mode, Mode::Input(Target::Selection), "setup failed");
            app.editor.set("draft");
            handle_key(&mut app, key('c', m));
            assert_eq!(
                app.mode,
                Mode::Normal,
                "input mode: C-c with {m:?} did not cancel"
            );
        }
    }

    #[test]
    fn only_shift_rides_along_with_a_normal_mode_binding() {
        for bits in 0..64u8 {
            let m = KeyModifiers::from_bits_truncate(bits);
            let bare = (m - KeyModifiers::SHIFT).is_empty();

            let mut app = annotated();
            handle_key(&mut app, key('x', m));
            assert_eq!(
                app.annotations.is_empty(),
                bare,
                "x with {m:?} reached remove_at_cursor"
            );

            let mut app = App::open("t.md".into(), DOC, Format::Markdown);
            handle_key(&mut app, key('q', m));
            assert_eq!(app.exit == Exit::Quit, bare, "q with {m:?}");

            let mut app = App::open("t.md".into(), DOC, Format::Markdown);
            handle_key(&mut app, key('c', m));
            if m.contains(KeyModifiers::CONTROL) {
                assert_eq!(app.exit, Exit::Quit, "C-c with {m:?} is the exit");
            } else {
                assert_eq!(
                    app.mode == Mode::Input(Target::Selection),
                    bare,
                    "c with {m:?}"
                );
            }
        }

        // …and the capitals, which only arrive with SHIFT set, still act.
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('J', KeyModifiers::SHIFT));
        assert!(app.cursor.line > 1, "S-J stopped moving a block");
        let pretty = app.pretty;
        handle_key(&mut app, key('P', KeyModifiers::SHIFT));
        assert_ne!(app.pretty, pretty, "S-P stopped toggling pretty");
        handle_key(&mut app, key('V', KeyModifiers::SHIFT));
        assert!(
            matches!(app.sel, Sel::Lines { .. }),
            "S-V stopped selecting lines"
        );
    }

    /// Only an unmodified character is typed, or SHIFT, which capitals carry: `Super-Z` must not insert a `Z`.
    #[test]
    fn input_mode_inserts_only_an_unmodified_character() {
        for bits in 0..64u8 {
            let m = KeyModifiers::from_bits_truncate(bits);
            let mut app = App::open("t.md".into(), DOC, Format::Markdown);
            handle_key(&mut app, key('c', KeyModifiers::NONE));
            assert_eq!(app.mode, Mode::Input(Target::Selection), "setup failed");
            handle_key(&mut app, key('Z', m));
            assert_eq!(
                app.editor.text() == "Z",
                (m - KeyModifiers::SHIFT).is_empty(),
                "Z with {m:?}"
            );
        }
    }

    #[test]
    fn a_ctrl_chord_keeps_its_meaning_when_alt_rides_along() {
        let doc: String = (1..=60).map(|i| format!("line {i}\n\n")).collect();
        for c in ['d', 'u', 'f', 'b', 'n', 'p'] {
            let mut moved = Vec::new();
            for m in [
                KeyModifiers::CONTROL,
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ] {
                let mut app = App::open("t.md".into(), &doc, Format::Markdown);
                app.geometry.viewport = 10;
                app.move_line(40);
                let start = app.cursor.line;
                handle_key(&mut app, key(c, m));
                assert_ne!(app.cursor.line, start, "C-{c} with {m:?} did nothing");
                moved.push(app.cursor.line);
            }
            assert_eq!(
                moved[0], moved[1],
                "C-M-{c} landed somewhere else than C-{c}"
            );
        }
    }

    #[test]
    fn the_peek_overlay_binds_no_alt_chord() {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('z', KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::Peek { .. }), "setup failed");
        handle_key(&mut app, key('q', KeyModifiers::ALT));
        assert!(
            matches!(app.overlay, Overlay::Peek { .. }),
            "M-q closed the overlay"
        );
        assert!(matches!(app.exit, Exit::Running { .. }));
        handle_key(&mut app, key('q', KeyModifiers::NONE));
        assert_eq!(
            app.overlay,
            Overlay::None,
            "plain q stopped closing the overlay"
        );
    }

    /// `C-c` stays bound so the overlay is never a room with no door. The other CONTROL chords are not.
    #[test]
    fn the_peek_overlay_binds_no_ctrl_chord_but_the_exit() {
        for c in ['q', 'z'] {
            let mut app = peeking();
            handle_key(&mut app, key(c, KeyModifiers::CONTROL));
            assert!(
                matches!(app.overlay, Overlay::Peek { .. }),
                "C-{c} closed the overlay"
            );
            assert!(matches!(app.exit, Exit::Running { .. }), "C-{c} quit");
        }

        for (c, code) in [('j', KeyCode::Down), ('k', KeyCode::Up)] {
            let mut app = peeking();
            app.overlay = Overlay::Peek { scroll: 3 };
            handle_key(&mut app, key(c, KeyModifiers::CONTROL));
            assert_eq!(
                app.overlay,
                Overlay::Peek { scroll: 3 },
                "C-{c} scrolled the overlay"
            );
            handle_key(&mut app, KeyEvent::new(code, KeyModifiers::CONTROL));
            assert_eq!(
                app.overlay,
                Overlay::Peek { scroll: 3 },
                "C-{code:?} scrolled the overlay"
            );
        }

        let mut app = peeking();
        handle_key(&mut app, key('j', KeyModifiers::NONE));
        assert_eq!(
            app.overlay,
            Overlay::Peek { scroll: 1 },
            "plain j stopped scrolling"
        );
        handle_key(&mut app, key('k', KeyModifiers::NONE));
        assert_eq!(
            app.overlay,
            Overlay::Peek { scroll: 0 },
            "plain k stopped scrolling"
        );
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(
            app.overlay,
            Overlay::None,
            "Esc stopped closing the overlay"
        );

        let mut app = peeking();
        handle_key(&mut app, key('z', KeyModifiers::NONE));
        assert_eq!(
            app.overlay,
            Overlay::None,
            "plain z stopped closing the overlay"
        );
    }

    const INPUT_TEXT: &str = "alpha beta gamma";
    /// Byte 8, `alpha be|ta gamma`: inside a word, so a motion or kill in the wrong direction lands somewhere visibly different.
    const INPUT_CURSOR: usize = 8;

    /// Input mode, one comment already committed so the history is not empty,
    /// `INPUT_TEXT` in the buffer and the cursor at `INPUT_CURSOR`.
    fn editing() -> App {
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        handle_key(&mut app, key('c', KeyModifiers::NONE));
        app.editor.set("older note");
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.annotations.len(), 1, "setup failed");

        handle_key(&mut app, key('c', KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Input(Target::Selection), "setup failed");
        app.editor.set(INPUT_TEXT);
        for _ in 0..(INPUT_TEXT.len() - INPUT_CURSOR) {
            app.editor.left();
        }
        assert_eq!(app.editor.row_col(), (0, INPUT_CURSOR), "setup failed");
        app
    }

    /// Every Input mode binding, checked against the buffer it should leave: a `C-k` wired to
    /// `kill_to_start` would still pass a bare "does something" check.
    ///
    /// `C-n` and `Down` need a `C-p` first: with nothing being browsed they are no-ops, and a row
    /// asserting "nothing happened" would pass whether or not they were bound.
    #[test]
    fn every_input_mode_binding_does_what_its_name_says() {
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let plain = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let chord = |c: char, m| key(c, m);

        // name, keys, expected text, expected (row, col), expected mode
        let table = vec![
            (
                "Enter",
                vec![plain(KeyCode::Enter)],
                "",
                (0, 0),
                Mode::Normal,
            ),
            ("Esc", vec![plain(KeyCode::Esc)], "", (0, 0), Mode::Normal),
            ("C-c", vec![chord('c', ctrl)], "", (0, 0), Mode::Normal),
            (
                "C-j",
                vec![chord('j', ctrl)],
                "alpha be\nta gamma",
                (1, 0),
                Mode::Input(Target::Selection),
            ),
            (
                "C-a",
                vec![chord('a', ctrl)],
                INPUT_TEXT,
                (0, 0),
                Mode::Input(Target::Selection),
            ),
            (
                "C-e",
                vec![chord('e', ctrl)],
                INPUT_TEXT,
                (0, 16),
                Mode::Input(Target::Selection),
            ),
            (
                "C-b",
                vec![chord('b', ctrl)],
                INPUT_TEXT,
                (0, 7),
                Mode::Input(Target::Selection),
            ),
            (
                "C-f",
                vec![chord('f', ctrl)],
                INPUT_TEXT,
                (0, 9),
                Mode::Input(Target::Selection),
            ),
            (
                "C-d",
                vec![chord('d', ctrl)],
                "alpha bea gamma",
                (0, 8),
                Mode::Input(Target::Selection),
            ),
            (
                "C-k",
                vec![chord('k', ctrl)],
                "alpha be",
                (0, 8),
                Mode::Input(Target::Selection),
            ),
            (
                "C-u",
                vec![chord('u', ctrl)],
                "ta gamma",
                (0, 0),
                Mode::Input(Target::Selection),
            ),
            (
                "C-w",
                vec![chord('w', ctrl)],
                "alpha ta gamma",
                (0, 6),
                Mode::Input(Target::Selection),
            ),
            (
                "C-h",
                vec![chord('h', ctrl)],
                "alpha bta gamma",
                (0, 7),
                Mode::Input(Target::Selection),
            ),
            (
                "C-p",
                vec![chord('p', ctrl)],
                "older note",
                (0, 10),
                Mode::Input(Target::Selection),
            ),
            (
                "C-p C-n",
                vec![chord('p', ctrl), chord('n', ctrl)],
                INPUT_TEXT,
                (0, 16),
                Mode::Input(Target::Selection),
            ),
            (
                "M-b",
                vec![chord('b', alt)],
                INPUT_TEXT,
                (0, 6),
                Mode::Input(Target::Selection),
            ),
            (
                "M-f",
                vec![chord('f', alt)],
                INPUT_TEXT,
                (0, 10),
                Mode::Input(Target::Selection),
            ),
            (
                "M-d",
                vec![chord('d', alt)],
                "alpha be gamma",
                (0, 8),
                Mode::Input(Target::Selection),
            ),
            (
                "M-Backspace",
                vec![KeyEvent::new(KeyCode::Backspace, alt)],
                "alpha ta gamma",
                (0, 6),
                Mode::Input(Target::Selection),
            ),
            (
                "Backspace",
                vec![plain(KeyCode::Backspace)],
                "alpha bta gamma",
                (0, 7),
                Mode::Input(Target::Selection),
            ),
            (
                "Delete",
                vec![plain(KeyCode::Delete)],
                "alpha bea gamma",
                (0, 8),
                Mode::Input(Target::Selection),
            ),
            (
                "Left",
                vec![plain(KeyCode::Left)],
                INPUT_TEXT,
                (0, 7),
                Mode::Input(Target::Selection),
            ),
            (
                "Right",
                vec![plain(KeyCode::Right)],
                INPUT_TEXT,
                (0, 9),
                Mode::Input(Target::Selection),
            ),
            (
                "Home",
                vec![plain(KeyCode::Home)],
                INPUT_TEXT,
                (0, 0),
                Mode::Input(Target::Selection),
            ),
            (
                "End",
                vec![plain(KeyCode::End)],
                INPUT_TEXT,
                (0, 16),
                Mode::Input(Target::Selection),
            ),
            (
                "Up",
                vec![plain(KeyCode::Up)],
                "older note",
                (0, 10),
                Mode::Input(Target::Selection),
            ),
            (
                "Up Down",
                vec![plain(KeyCode::Up), plain(KeyCode::Down)],
                INPUT_TEXT,
                (0, 16),
                Mode::Input(Target::Selection),
            ),
            (
                "Z",
                vec![chord('Z', KeyModifiers::SHIFT)],
                "alpha beZta gamma",
                (0, 9),
                Mode::Input(Target::Selection),
            ),
        ];

        for (name, keys, text, at, mode) in table {
            let mut app = editing();
            for k in keys {
                handle_key(&mut app, k);
            }
            assert_eq!(app.editor.text(), text, "{name}: text");
            assert_eq!(app.editor.row_col(), at, "{name}: cursor");
            assert_eq!(app.mode, mode, "{name}: mode");
        }

        // Enter, Esc and C-c all leave Normal mode over an empty buffer; what
        // separates committing from cancelling is whether the comment survived.
        let mut app = editing();
        handle_key(&mut app, plain(KeyCode::Enter));
        assert_eq!(app.annotations.len(), 2, "Enter did not commit");
        assert_eq!(app.annotations[1].text, INPUT_TEXT);
        for cancel in [plain(KeyCode::Esc), chord('c', ctrl)] {
            let mut app = editing();
            handle_key(&mut app, cancel);
            assert_eq!(app.annotations.len(), 1, "{cancel:?} committed the comment");
        }
    }

    #[test]
    fn a_kill_key_that_kills_nothing_leaves_the_draft_recallable() {
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let plain = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let chord = |c: char, m| key(c, m);
        let home = chord('a', ctrl);

        for (name, keys) in [
            ("C-p C-k", vec![chord('k', ctrl)]),
            ("C-p M-d", vec![chord('d', alt)]),
            ("C-p C-a C-u", vec![home, chord('u', ctrl)]),
            (
                "C-p C-a M-DEL",
                vec![home, KeyEvent::new(KeyCode::Backspace, alt)],
            ),
            ("C-p C-a C-w", vec![home, chord('w', ctrl)]),
            ("C-p C-d", vec![chord('d', ctrl)]),
            ("C-p C-a BS", vec![home, plain(KeyCode::Backspace)]),
        ] {
            let mut app = editing();
            handle_key(&mut app, chord('p', ctrl));
            assert_eq!(app.editor.text(), "older note", "{name}: setup failed");
            for k in keys {
                handle_key(&mut app, k);
            }
            assert_eq!(app.editor.text(), "older note", "{name}: killed something");
            handle_key(&mut app, chord('n', ctrl));
            assert_eq!(app.editor.text(), INPUT_TEXT, "{name}: draft lost");
        }
    }

    #[test]
    fn a_recalled_comment_you_have_edited_is_not_your_draft() {
        let ctrl = KeyModifiers::CONTROL;
        let chord = |c: char, m| key(c, m);

        let mut app = editing();
        handle_key(&mut app, chord('p', ctrl));
        assert_eq!(app.editor.text(), "older note");
        handle_key(&mut app, key('!', KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "older note!", "setup failed");

        // Off to look at the history again. The edit is discarded — it never
        // had a slot — but the draft is still in the one slot there is.
        handle_key(&mut app, chord('p', ctrl));
        assert_eq!(app.editor.text(), "older note", "the edit was parked");
        handle_key(&mut app, chord('n', ctrl));
        assert_eq!(app.editor.text(), INPUT_TEXT, "draft lost");

        // And it commits as itself, not as a copy of the history entry.
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.annotations.len(), 2);
        assert_eq!(app.annotations[1].text, INPUT_TEXT);
    }

    #[test]
    fn up_and_down_walk_the_rows_before_the_history() {
        let plain = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let mut app = editing();
        app.editor.set("row one\nrow two\nrow three");
        handle_key(&mut app, plain(KeyCode::Up));
        assert_eq!(
            app.editor.row_col(),
            (1, 7),
            "Up did not go to the row above"
        );
        handle_key(&mut app, plain(KeyCode::Up));
        assert_eq!(app.editor.row_col(), (0, 7));
        assert_eq!(app.editor.text(), "row one\nrow two\nrow three");

        // From the first row, Up is the history — and Down comes back to the
        // draft, whose rows it then walks as rows again.
        handle_key(&mut app, plain(KeyCode::Up));
        assert_eq!(app.editor.text(), "older note");
        handle_key(&mut app, plain(KeyCode::Down));
        assert_eq!(app.editor.text(), "row one\nrow two\nrow three");
        assert_eq!(
            app.editor.row_col(),
            (2, 9),
            "restored with the cursor at the end"
        );
        handle_key(&mut app, plain(KeyCode::Up));
        assert_eq!(app.editor.row_col(), (1, 7));
        handle_key(&mut app, plain(KeyCode::Down));
        assert_eq!(app.editor.row_col(), (2, 7));

        handle_key(&mut app, plain(KeyCode::Up));
        handle_key(&mut app, key('p', KeyModifiers::CONTROL));
        assert_eq!(app.editor.text(), "older note");
    }

    #[test]
    fn a_cancelled_comment_comes_back_with_one_recall() {
        let draft = "first line\nsecond line";
        for cancel in [
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            key('c', KeyModifiers::CONTROL),
        ] {
            let mut app = App::open("t.md".into(), DOC, Format::Markdown);
            handle_key(&mut app, key('c', KeyModifiers::NONE));
            handle_event(&mut app, Event::Paste(draft.into()));
            handle_key(&mut app, cancel);
            assert_eq!(app.mode, Mode::Normal, "{cancel:?} did not cancel");
            assert!(app.annotations.is_empty(), "{cancel:?} committed");
            assert!(app.status.contains("C-p"), "{}", app.status);

            handle_key(&mut app, key('c', KeyModifiers::NONE));
            assert_eq!(app.editor.text(), "", "a new comment starts empty");
            handle_key(&mut app, key('p', KeyModifiers::CONTROL));
            assert_eq!(app.editor.text(), draft, "{cancel:?} lost the draft");
        }
    }

    #[test]
    fn a_multi_line_paste_is_comment_text_not_keystrokes() {
        let mut app = annotated();
        handle_key(&mut app, key('c', KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Input(Target::Selection), "setup failed");
        handle_event(&mut app, Event::Paste("see:\r\nxx\rq".into()));
        assert_eq!(
            app.mode,
            Mode::Input(Target::Selection),
            "the paste committed the comment"
        );
        assert_eq!(app.editor.text(), "see:\nxx\nq");
        assert_eq!(app.annotations.len(), 1, "the paste removed an annotation");
        assert!(matches!(app.exit, Exit::Running { .. }), "the paste quit");

        // Enter is still the only commit, and the comment keeps its rows.
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.annotations.len(), 2);
        assert_eq!(app.annotations[1].text, "see:\nxx\nq");
    }

    #[test]
    fn a_paste_in_normal_mode_is_ignored_not_replayed() {
        let mut app = annotated();
        let cursor = app.cursor;
        handle_event(&mut app, Event::Paste("xxJjq\nc".into()));
        assert_eq!(
            app.annotations.len(),
            1,
            "x from a paste removed an annotation"
        );
        assert!(
            matches!(app.exit, Exit::Running { .. }),
            "q from a paste quit"
        );
        assert_eq!(
            app.mode,
            Mode::Normal,
            "c or \\n from a paste began a comment"
        );
        assert_eq!(app.cursor, cursor, "j/J from a paste moved the cursor");
        assert!(app.status.contains("paste ignored"), "{}", app.status);

        let mut app = peeking();
        handle_event(&mut app, Event::Paste("q".into()));
        assert!(
            matches!(app.overlay, Overlay::Peek { .. }) && matches!(app.exit, Exit::Running { .. }),
            "a paste closed the overlay or quit"
        );
    }

    #[test]
    fn a_failed_result_write_still_hands_back_the_feedback() {
        let bad = tmp("finish-no-such-dir").join("out.json");
        let (feedback, code) = finish(&annotated(), Some(bad.to_str().unwrap()), &End::Quit);
        assert_eq!(code, 2, "a failed write must still exit 2");
        assert!(
            feedback.contains("keep me"),
            "the rescued annotations went with the failed write: {feedback:?}"
        );
        assert!(!bad.exists(), "the write was supposed to fail");
    }

    #[test]
    fn finish_writes_the_result_and_grades_the_session() {
        let dir = scratch("finish");

        let out = dir.join("out.json");
        let (feedback, code) = finish(&annotated(), Some(out.to_str().unwrap()), &End::Quit);
        assert_eq!(code, 1, "annotations are changes-requested");
        assert!(feedback.contains("keep me"));
        let json = std::fs::read_to_string(&out).unwrap();
        assert!(json.contains("keep me"), "{json}");
        assert!(json.contains("changes-requested"), "{json}");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["final"], true, "the human quit, so this is the verdict");

        // A clean review still writes the file: "no annotations" is a verdict. Only stdout is empty.
        let clean = dir.join("clean.json");
        let app = App::open("t.md".into(), DOC, Format::Markdown);
        let (feedback, code) = finish(&app, Some(clean.to_str().unwrap()), &End::Quit);
        assert_eq!(code, 0);
        assert!(feedback.is_empty(), "{feedback:?}");
        assert!(std::fs::read_to_string(&clean)
            .unwrap()
            .contains("approved"));

        let (feedback, code) = finish(&annotated(), None, &End::Quit);
        assert_eq!(code, 1);
        assert!(feedback.contains("keep me"));
        let (feedback, code) = finish(
            &App::open("t.md".into(), DOC, Format::Markdown),
            None,
            &End::Quit,
        );
        assert_eq!(code, 0);
        assert_eq!(feedback, "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn entries(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    #[test]
    fn a_result_write_is_all_or_nothing_and_keeps_links_and_modes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("atomic");
        let out = dir.join("out.json");
        let arg = out.to_str().unwrap();

        write_atomic(arg, "one").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "one");
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(arg, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "two");
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the replacement lost the file's mode");
        assert_eq!(entries(&dir), ["out.json"], "a temporary file was left");

        let link = dir.join("link.json");
        std::os::unix::fs::symlink("out.json", &link).unwrap();
        write_atomic(link.to_str().unwrap(), "three").unwrap();
        assert!(link.is_symlink(), "the rename replaced the link");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "three");

        std::fs::write(
            dir.join(format!(".out.json.marginal-{}.tmp", std::process::id())),
            "stale",
        )
        .unwrap();
        write_atomic(arg, "four").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "four");
        assert_eq!(entries(&dir), ["link.json", "out.json"]);

        assert!(write_atomic(dir.join("gone/x.json").to_str().unwrap(), "x").is_err());
        assert!(write_atomic("", "x").is_err());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "four");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The rename needs a new file in the directory, so a writable result in a directory that takes none must be refused up front.
    #[cfg(unix)]
    #[test]
    fn preflight_refuses_a_writable_file_in_a_directory_that_takes_no_new_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("ro-dir");
        let out = dir.join("out.json");
        std::fs::write(&out, "keep").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root writes anywhere, and then there is nothing to refuse.
        let root = std::fs::write(dir.join("probe"), "").is_ok();
        let refused = preflight(out.to_str().unwrap()).is_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !root {
            assert!(refused, "a result that cannot be renamed into place passed");
        }
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_change_to_the_annotations_is_on_disk_before_the_next_key() {
        let dir = scratch("autosave");
        let out = dir.join("out.json");
        let path = out.to_str().unwrap();
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap()
        };
        let press = |app: &mut App, save: &mut Autosave, k: KeyEvent| {
            handle_event(app, Event::Key(k));
            save.after_event(app);
        };
        let plain = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);

        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        let mut save = Autosave::new(&app, Some(path));
        press(&mut app, &mut save, plain(KeyCode::Char('j')));
        press(&mut app, &mut save, plain(KeyCode::Char('c')));
        press(&mut app, &mut save, plain(KeyCode::Char('x')));
        assert!(
            !out.exists(),
            "a file appeared before anything was committed"
        );

        press(&mut app, &mut save, plain(KeyCode::Enter));
        let v = read();
        assert_eq!(v["final"], false, "{v}");
        assert_eq!(v["annotations"][0]["text"], "x", "{v}");
        assert_eq!(v["decision"], "changes-requested");

        // Only a change writes: a motion over an unchanged review does not
        // bring back a file somebody else removed.
        std::fs::remove_file(&out).unwrap();
        press(&mut app, &mut save, plain(KeyCode::Char('k')));
        assert!(!out.exists(), "a key that changed nothing rewrote the file");

        press(&mut app, &mut save, plain(KeyCode::Char('x')));
        let v = read();
        assert_eq!(v["annotations"].as_array().unwrap().len(), 0, "{v}");
        assert_eq!(v["decision"], "approved");
        assert_eq!(v["final"], false);

        let (_, code) = finish(&app, Some(path), &End::Quit);
        assert_eq!((code, read()["final"].clone()), (0, true.into()));

        let mut app = annotated();
        let mut none = Autosave::new(&app, None);
        none.after_event(&mut app);
        assert!(!app.status.contains("autosave"), "{}", app.status);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_autosave_says_so_on_the_status_line() {
        let bad = tmp("autosave-no-such-dir").join("out.json");
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        let mut save = Autosave::new(&app, bad.to_str());
        handle_key(&mut app, key('c', KeyModifiers::NONE));
        app.editor.set("note");
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        save.after_event(&mut app);
        assert!(app.status.starts_with("autosave failed"), "{}", app.status);
    }

    enum Step {
        Ev(Event),
        Idle,
        Fail,
        Signal(i32),
        Panic,
    }

    /// A terminal that plays a script. Running off its end is an error, so a
    /// loop that fails to stop shows up as `End::Failed("script ran out")`
    /// rather than as a hung test.
    struct Fake<'a> {
        steps: std::collections::VecDeque<Step>,
        stop: &'a AtomicUsize,
        alive: bool,
        /// Fail the draw with this 1-based number; 0 never fails.
        fail_draw: usize,
        draws: usize,
        waits: usize,
    }

    impl<'a> Fake<'a> {
        fn new(stop: &'a AtomicUsize, steps: Vec<Step>) -> Self {
            Self {
                steps: steps.into(),
                stop,
                alive: true,
                fail_draw: 0,
                draws: 0,
                waits: 0,
            }
        }
    }

    impl Screen for Fake<'_> {
        fn draw(&mut self, _: &mut App) -> io::Result<()> {
            self.draws += 1;
            if self.draws == self.fail_draw {
                return Err(io::Error::other("draw failed"));
            }
            Ok(())
        }

        fn next(&mut self, _: Duration) -> io::Result<Option<Event>> {
            self.waits += 1;
            match self.steps.pop_front() {
                Some(Step::Ev(e)) => Ok(Some(e)),
                Some(Step::Idle) => Ok(None),
                Some(Step::Fail) => Err(io::Error::other("read failed")),
                Some(Step::Signal(n)) => {
                    self.stop
                        .store(usize::try_from(n).unwrap(), Ordering::Relaxed);
                    Ok(None)
                }
                Some(Step::Panic) => panic!("injected panic mid-session"),
                None => Err(io::Error::other("script ran out")),
            }
        }

        fn alive(&self) -> bool {
            self.alive
        }
    }

    fn comment(text: &str) -> Vec<Step> {
        let k = |c| Step::Ev(Event::Key(KeyEvent::new(c, KeyModifiers::NONE)));
        let mut v = vec![k(KeyCode::Char('c'))];
        v.extend(text.chars().map(|c| k(KeyCode::Char(c))));
        v.push(k(KeyCode::Enter));
        v
    }

    fn session(
        name: &str,
        steps: Vec<Step>,
        tweak: impl FnOnce(&mut Fake),
    ) -> (End, u8, String, serde_json::Value) {
        let dir = scratch(name);
        let out = dir.join("out.json");
        let path = out.to_str().unwrap();
        let stop = AtomicUsize::new(0);
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        let mut save = Autosave::new(&app, Some(path));
        let mut fake = Fake::new(&stop, steps);
        tweak(&mut fake);
        let end = run_loop(&mut app, &mut fake, &stop, &mut save);
        let (feedback, code) = finish(&app, Some(path), &end);
        let json = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (end, code, feedback, json)
    }

    #[test]
    fn a_stop_signal_ends_the_session_through_finish() {
        for sig in STOP_SIGNALS {
            let mut steps = comment("keep me");
            steps.push(Step::Idle);
            steps.push(Step::Signal(sig));
            let (end, code, feedback, json) = session("signal", steps, |_| {});
            assert!(
                matches!(end, End::Signal(n) if n == usize::try_from(sig).unwrap()),
                "{end:?}"
            );
            assert_eq!(code, 2, "a signal is not the human's verdict");
            assert!(feedback.contains("keep me"), "{feedback:?}");
            assert_eq!(json["final"], false, "{json}");
            assert_eq!(json["annotations"][0]["text"], "keep me");
            assert!(end.reason().unwrap().contains("SIG"), "{:?}", end.reason());
        }
    }

    /// A draw or read error still writes the review, and is not retried: a terminal that errors forever cannot keep the loop spinning.
    #[test]
    fn a_terminal_error_still_writes_the_review() {
        let mut steps = comment("keep me");
        steps.push(Step::Fail);
        steps.push(Step::Idle);
        let (end, code, feedback, json) = session("read-error", steps, |_| {});
        assert!(
            matches!(&end, End::Failed(e) if e.to_string() == "read failed"),
            "{end:?}"
        );
        assert_eq!(code, 2);
        assert!(feedback.contains("keep me"));
        assert_eq!(json["annotations"][0]["text"], "keep me");
        assert_eq!(json["final"], false);

        // A draw that fails: the one after the Enter that committed.
        let steps = comment("keep me");
        let enter_draw = steps.len() + 1;
        let (end, code, feedback, json) =
            session("draw-error", steps, |f| f.fail_draw = enter_draw);
        assert!(
            matches!(&end, End::Failed(e) if e.to_string() == "draw failed"),
            "{end:?}"
        );
        assert_eq!(code, 2);
        assert!(feedback.contains("keep me"));
        assert_eq!(json["annotations"][0]["text"], "keep me");
    }

    #[test]
    fn a_terminal_that_went_away_ends_the_session_on_the_next_tick() {
        let mut steps = comment("keep me");
        steps.extend((0..50).map(|_| Step::Idle));
        let (end, code, _, json) = session("hangup", steps, |f| f.alive = false);
        assert!(
            matches!(&end, End::Failed(e) if e.to_string().contains("went away")),
            "{end:?}"
        );
        assert_eq!(code, 2);
        assert_eq!(json["annotations"][0]["text"], "keep me");

        let stop = AtomicUsize::new(0);
        let mut app = App::open("t.md".into(), DOC, Format::Markdown);
        let mut save = Autosave::new(&app, None);
        let mut fake = Fake::new(&stop, (0..5).map(|_| Step::Idle).collect());
        fake.alive = false;
        let _ = run_loop(&mut app, &mut fake, &stop, &mut save);
        assert_eq!(fake.waits, 1, "a dead terminal was waited on again");

        // A live one idles through every tick — and without redrawing: one
        // draw up front, one per event, none per tick.
        let mut fake = Fake::new(&stop, comment("x"));
        fake.steps.extend((0..5).map(|_| Step::Idle));
        let _ = run_loop(&mut app, &mut fake, &stop, &mut save);
        assert_eq!(fake.waits, 3 + 5 + 1, "the script did not run to its end");
        assert_eq!(fake.draws, 1 + 3, "an idle tick redrew");
    }

    #[test]
    fn a_panic_mid_session_still_writes_the_review() {
        let mut steps = comment("keep me");
        steps.push(Step::Panic);
        let (end, code, feedback, json) = session("panic", steps, |_| {});
        assert!(matches!(end, End::Panicked), "{end:?}");
        assert_eq!(code, 2);
        assert!(feedback.contains("keep me"));
        assert_eq!(json["annotations"][0]["text"], "keep me");
        assert_eq!(json["final"], false);
    }

    #[test]
    fn only_a_quit_is_final() {
        let mut steps = comment("keep me");
        steps.push(Step::Ev(Event::Key(key('q', KeyModifiers::NONE))));
        let (end, code, _, json) = session("quit", steps, |_| {});
        assert!(end.is_quit() && end.reason().is_none(), "{end:?}");
        assert_eq!((code, json["final"].clone()), (1, true.into()));
    }
}
