//! The IBus engines the daemon knows, each with the XKB layout and variant
//! it applies in sway and the label data its input source is named with.
//!
//! As in GNOME, the running ibus-daemon decides which engines exist once it
//! has answered: [`crate::input_method`] hands its engine list over with
//! [`follow_ibus`] each time it connects to an ibus-daemon. The last list
//! stays in force while IBus is away.
//!
//! Before that, and in sessions without an input method, the engines are
//! read from IBus's component files the way ibus-daemon builds its own list:
//! a component either spells its engines out in its `<engines>` element or
//! names a command there (`<engines exec="…">`) that prints them. Unlike
//! ibus-daemon, which waits for a command however long it takes, a command
//! gets [`COMMAND_TIME_LIMIT`], and the commands of different components run
//! side by side. As ibus-daemon does with its registry cache, what a
//! component gave is kept until its file or one of its observed paths
//! changes, so each command runs once per change.

use crate::shell;
use log::{info, warn};
use quick_xml::escape::{resolve_predefined_entity, unescape};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// An IBus engine's own label data, from its description.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineLabel {
    pub symbol: String,
    pub language: String,
    pub longname: String,
}

/// An IBus engine's description: the layout and variant it applies in
/// sway, and its own label data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineDesc {
    pub layout: String,
    pub variant: String,
    pub label: EngineLabel,
}

impl EngineDesc {
    /// The description of an engine with the layout and variant IBus gives
    /// it, mapped for sway (see [`engine_layout`]).
    pub fn new(layout: &str, variant: &str, label: EngineLabel) -> EngineDesc {
        let (layout, variant) = engine_layout(layout, variant);
        EngineDesc {
            layout,
            variant,
            label,
        }
    }
}

/// Engine descriptions by engine name.
pub type Engines = HashMap<String, EngineDesc>;

/// The layout of an engine whose description names none (or `default`).
pub const DEFAULT_LAYOUT: &str = "us";

/// Where IBus looks for components when `IBUS_COMPONENT_PATH` is unset.
const COMPONENT_DIR: &str = "/usr/share/ibus/component";

/// How long a component's command may run before it is stopped.
const COMMAND_TIME_LIMIT: Duration = Duration::from_secs(5);

/// How often a running command is checked once its output has ended.
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How deep below an observed directory its entries are followed.
const MAX_OBSERVED_DEPTH: usize = 16;

/// The engine list the session's IBus last reported, once it has answered.
static IBUS_ENGINES: Mutex<Option<Arc<Engines>>> = Mutex::new(None);

/// What the component files gave.
static COMPONENTS: Mutex<Option<Components>> = Mutex::new(None);

/// Those to tell when IBus reports a new engine list.
static WATCHERS: Mutex<Vec<glib::Sender<()>>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The engines installed for this session: those IBus reports once it has
/// answered, else those the component files describe.
pub fn installed() -> Arc<Engines> {
    if let Some(engines) = lock(&IBUS_ENGINES).clone() {
        return engines;
    }
    lock(&COMPONENTS)
        .get_or_insert_with(Components::default)
        .refresh()
}

/// Follow the engine list IBus reported: it decides from now on. Watchers
/// are told when it differs from the list in force.
pub fn follow_ibus(engines: Engines) {
    let mut current = lock(&IBUS_ENGINES);
    if current.as_deref() == Some(&engines) {
        return;
    }
    info!("IBus lists {} engines", engines.len());
    *current = Some(Arc::new(engines));
    drop(current);
    lock(&WATCHERS).retain(|watcher| watcher.send(()).is_ok());
}

/// A receiver that gets a message each time IBus reports an engine list
/// that differs from the one in force. Attach it to the main context.
pub fn watch() -> glib::Receiver<()> {
    let (sender, receiver) = glib::MainContext::channel(glib::PRIORITY_DEFAULT);
    lock(&WATCHERS).push(sender);
    receiver
}

/// The layout and variant sway gets for an engine description, as GNOME
/// Flashback maps them, made safe for sway: options in brackets after the
/// layout are dropped (as GNOME ignores engine options), an empty, `default`
/// or `*` layout is the default layout, and a `default` variant is none.
pub fn engine_layout(layout: &str, variant: &str) -> (String, String) {
    let layout = layout.trim();
    let layout = match layout.find('[') {
        Some(start) if layout.ends_with(']') => layout[..start].trim_end(),
        _ => layout,
    };
    let layout = match layout {
        "" | "default" | "*" => DEFAULT_LAYOUT,
        layout => layout,
    };
    let variant = match variant.trim() {
        "default" => "",
        variant => variant,
    };
    (layout.to_string(), variant.to_string())
}

/// The state of a path that decides whether what was read from it still
/// holds: whether it exists, its modification time and size, and for a
/// directory the state of each entry below it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PathState {
    Missing,
    File {
        modified: Option<SystemTime>,
        size: u64,
    },
    Directory {
        modified: Option<SystemTime>,
        entries: Vec<(OsString, PathState)>,
    },
}

impl PathState {
    fn of(path: &Path) -> PathState {
        PathState::below(path, MAX_OBSERVED_DEPTH)
    }

    fn below(path: &Path, depth: usize) -> PathState {
        let Ok(metadata) = fs::metadata(path) else {
            return PathState::Missing;
        };
        let modified = metadata.modified().ok();
        if !metadata.is_dir() {
            return PathState::File {
                modified,
                size: metadata.len(),
            };
        }
        let mut entries: Vec<(OsString, PathState)> = match fs::read_dir(path) {
            Ok(entries) if depth > 0 => entries
                .flatten()
                .map(|entry| {
                    let state = PathState::below(&entry.path(), depth - 1);
                    (entry.file_name(), state)
                })
                .collect(),
            _ => Vec::new(),
        };
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        PathState::Directory { modified, entries }
    }
}

/// What was read from one component file.
struct Component {
    /// The file's state when it was read.
    state: PathState,
    /// The component's observed paths, with their states when it was read.
    observed: Vec<(PathBuf, PathState)>,
    /// Its engines, in description order.
    engines: Vec<(String, EngineDesc)>,
}

impl Component {
    fn still_holds(&self, state: &PathState) -> bool {
        self.state == *state
            && self
                .observed
                .iter()
                .all(|(path, state)| PathState::of(path) == *state)
    }
}

/// One `<engines>` element of a component: its command, if it names one,
/// and the engines spelled out inside it.
struct EngineList {
    command: Option<String>,
    engines: Vec<(String, EngineDesc)>,
}

/// A component file read anew, before its commands ran.
struct Pending {
    path: PathBuf,
    state: PathState,
    observed: Vec<(PathBuf, PathState)>,
    lists: Vec<EngineList>,
}

#[derive(Default)]
struct Components {
    /// By component file.
    read: HashMap<PathBuf, Component>,
    /// The engines of every component, merged in the order IBus reads them.
    engines: Arc<Engines>,
}

impl Components {
    /// The engines the component files describe now. Files that changed
    /// since they were read are read again, and their commands run again.
    fn refresh(&mut self) -> Arc<Engines> {
        let files = component_files();
        let mut changed = false;
        let mut kept = HashMap::new();
        let mut pending = Vec::new();
        for path in &files {
            let state = PathState::of(path);
            if let Some(component) = self.read.remove(path) {
                if component.still_holds(&state) {
                    kept.insert(path.clone(), component);
                    continue;
                }
            }
            changed = true;
            pending.push(read_component(path, state));
        }
        // Components whose file went away.
        changed |= !self.read.is_empty();
        for component in run_commands(pending) {
            kept.insert(component.0, component.1);
        }
        self.read = kept;
        if changed {
            let mut engines = Engines::new();
            for component in files.iter().filter_map(|path| self.read.get(path)) {
                engines.extend(component.engines.iter().cloned());
            }
            self.engines = Arc::new(engines);
        }
        self.engines.clone()
    }
}

/// The component files in IBus's component directories
/// (`$IBUS_COMPONENT_PATH`, else `/usr/share/ibus/component`), in the order
/// their engines are merged: later ones replace earlier ones of the same name.
fn component_files() -> Vec<PathBuf> {
    let dirs: Vec<PathBuf> = match env::var_os("IBUS_COMPONENT_PATH") {
        Some(path) => env::split_paths(&path).collect(),
        None => vec![PathBuf::from(COMPONENT_DIR)],
    };
    let mut files = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "xml"))
            .collect();
        paths.sort();
        files.extend(paths);
    }
    files
}

/// Read a component file. A file that can't be read, or isn't a component
/// description, is remembered as one without engines.
fn read_component(path: &Path, state: PathState) -> Pending {
    let mut pending = Pending {
        path: path.to_path_buf(),
        state,
        observed: Vec::new(),
        lists: Vec::new(),
    };
    let component = match fs::read(path).map(String::from_utf8) {
        Ok(Ok(text)) => read_xml(&text),
        _ => None,
    };
    let Some(component) = component.filter(|c| c.name == "component") else {
        warn!("{} is not an IBus component description", path.display());
        return pending;
    };
    for paths in component.elements("observed-paths") {
        for observed in paths.elements("path") {
            let observed = observed_path(observed.text.trim());
            let state = PathState::of(&observed);
            pending.observed.push((observed, state));
        }
    }
    for list in component.elements("engines") {
        pending.lists.push(EngineList {
            command: list.attribute("exec").map(str::to_string),
            engines: engine_descriptions(list),
        });
    }
    pending
}

/// An element of an XML document: its name, its attributes, the text
/// directly inside it and its child elements.
#[derive(Debug, Default)]
struct Element {
    name: String,
    attributes: Vec<(String, String)>,
    text: String,
    children: Vec<Element>,
}

impl Element {
    fn new(start: &BytesStart) -> Option<Element> {
        let mut element = Element {
            name: str::from_utf8(start.name().as_ref()).ok()?.to_string(),
            ..Element::default()
        };
        for attribute in start.attributes() {
            let attribute = attribute.ok()?;
            let name = str::from_utf8(attribute.key.as_ref()).ok()?.to_string();
            // Line ends and blanks in a value read as spaces, as in XML;
            // references are replaced after that.
            let value = str::from_utf8(&attribute.value).ok()?;
            let value = value.replace("\r\n", " ").replace(['\t', '\n', '\r'], " ");
            let value = unescape(&value).ok()?.into_owned();
            element.attributes.push((name, value));
        }
        Some(element)
    }

    /// The value of the attribute `name`.
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The child elements named `name`, in document order.
    fn elements<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |e| e.name == name)
    }

    /// The text of the first child element named `name`, without leading
    /// or trailing blanks.
    fn child_text(&self, name: &str) -> Option<String> {
        self.elements(name)
            .next()
            .map(|e| e.text.trim().to_string())
    }
}

/// The root element of an XML document, or `None` if the document isn't
/// well-formed. As in GLib's markup reader, which IBus reads these files
/// with, an XML declaration counts as a processing instruction wherever it
/// is, and comments aren't checked.
fn read_xml(text: &str) -> Option<Element> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = Reader::from_str(text);
    let mut open: Vec<Element> = Vec::new();
    let mut root = None;
    loop {
        let event = reader.read_event().ok()?;
        let ignorable = matches!(
            event,
            Event::Text(_) | Event::Comment(_) | Event::PI(_) | Event::Decl(_) | Event::Eof
        );
        // After the root element: only blanks, comments and processing
        // instructions.
        if root.is_some() && !ignorable {
            return None;
        }
        let closed = match event {
            Event::Start(start) => {
                open.push(Element::new(&start)?);
                None
            }
            Event::Empty(start) => Some(Element::new(&start)?),
            // quick-xml checks that end tags match.
            Event::End(_) => open.pop(),
            Event::Text(text) => {
                let text = text.xml10_content().ok()?;
                match open.last_mut() {
                    Some(parent) => parent.text.push_str(&text),
                    None if text.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r')) => (),
                    None => return None,
                }
                None
            }
            Event::CData(data) => {
                open.last_mut()?.text.push_str(&data.xml10_content().ok()?);
                None
            }
            Event::GeneralRef(reference) => {
                let parent = open.last_mut()?;
                match reference.resolve_char_ref().ok()? {
                    Some(c) => parent.text.push(c),
                    None => parent
                        .text
                        .push_str(resolve_predefined_entity(&reference.decode().ok()?)?),
                }
                None
            }
            Event::DocType(_) if open.is_empty() => None,
            Event::DocType(_) => return None,
            Event::Comment(_) | Event::PI(_) | Event::Decl(_) => None,
            Event::Eof => break,
        };
        if let Some(element) = closed {
            match open.last_mut() {
                Some(parent) => parent.children.push(element),
                None => root = Some(element),
            }
        }
    }
    root.filter(|_| open.is_empty())
}

/// An observed path as IBus reads it: `~` stands for the home directory.
fn observed_path(path: &str) -> PathBuf {
    match (path.strip_prefix('~'), env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

/// The `<engine>` descriptions inside an `<engines>` element.
fn engine_descriptions(engines: &Element) -> Vec<(String, EngineDesc)> {
    engines
        .elements("engine")
        .filter_map(|engine| {
            let name = engine.child_text("name").filter(|n| !n.is_empty())?;
            let text = |name| engine.child_text(name).unwrap_or_default();
            let label = EngineLabel {
                symbol: text("symbol"),
                language: text("language"),
                longname: text("longname"),
            };
            let desc = EngineDesc::new(&text("layout"), &text("layout_variant"), label);
            Some((name, desc))
        })
        .collect()
}

/// Run the commands of the components read anew, all at once, and give
/// each component with its engines: those its commands printed, or for a
/// command that failed, the engines spelled out next to it.
fn run_commands(pending: Vec<Pending>) -> Vec<(PathBuf, Component)> {
    let running: Vec<Vec<_>> = pending
        .iter()
        .map(|component| {
            component
                .lists
                .iter()
                .map(|list| {
                    let command = list.command.clone()?;
                    Some(thread::spawn(move || command_engines(&command)))
                })
                .collect()
        })
        .collect();
    pending
        .into_iter()
        .zip(running)
        .map(|(component, running)| {
            let mut engines = Vec::new();
            for (list, run) in component.lists.into_iter().zip(running) {
                let printed = run.and_then(|run| run.join().ok().flatten());
                engines.extend(printed.unwrap_or(list.engines));
            }
            let read = Component {
                state: component.state,
                observed: component.observed,
                engines,
            };
            (component.path, read)
        })
        .collect()
}

/// The engines a component's command prints, if it prints an `<engines>`
/// document within the time limit. Its exit status doesn't matter.
fn command_engines(command: &str) -> Option<Vec<(String, EngineDesc)>> {
    let Some(output) = run_command(command, COMMAND_TIME_LIMIT) else {
        warn!("IBus component command `{command}` gave no engine list");
        return None;
    };
    match String::from_utf8(output).map(|text| read_xml(&text)) {
        Ok(Some(root)) if root.name == "engines" => Some(engine_descriptions(&root)),
        _ => {
            warn!("IBus component command `{command}` printed no engine list");
            None
        }
    }
}

/// Run a command line as IBus does (split as by GLib, with no shell, the
/// daemon's environment, no input and its errors ignored) and give its
/// output once it has ended and the command has exited. A command still
/// running after `limit`, with all it started, is stopped instead.
fn run_command(command: &str, limit: Duration) -> Option<Vec<u8>> {
    let started = Instant::now();
    let argv = shell::parse_argv(command)?;
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own process group, so that it can be stopped with every
        // process it started.
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            warn!("Cannot run `{command}`: {e}");
            return None;
        }
    };
    // The output is read as it comes: a command that prints more than a
    // pipe holds waits for its reader before it can exit.
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let read = stdout.read_to_end(&mut output).map(|_| output);
        let _ = sender.send(read);
    });
    let deadline = started + limit;
    if let Ok(Ok(output)) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return Some(output),
                Ok(None) if Instant::now() < deadline => thread::sleep(COMMAND_POLL_INTERVAL),
                Ok(None) => break,
                Err(e) => {
                    warn!("`{command}`: {e}");
                    break;
                }
            }
        }
    }
    warn!(
        "`{command}` did not finish within {} s, stopping it",
        limit.as_secs()
    );
    stop(&mut child);
    None
}

/// Stop a command's process group, and reap the command.
fn stop(child: &mut Child) {
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    let group = child.id() as i32;
    // SAFETY: kill(2) only sends a signal; the group is the one the command
    // was started in, and the command is not reaped yet, so its id still
    // names that group.
    if unsafe { kill(-group, SIGKILL) } != 0 {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::{
        command_engines, engine_layout, read_component, run_command, run_commands, EngineDesc,
        EngineLabel, PathState,
    };
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use std::{env, fs, process};

    #[test]
    fn engine_layouts_are_made_safe_for_sway() {
        for ((layout, variant), expected) in [
            (("jp", ""), ("jp", "")),
            (("kr", "kr104"), ("kr", "kr104")),
            (("", ""), ("us", "")),
            (("default", "dvorak"), ("us", "dvorak")),
            (("*", ""), ("us", "")),
            (("default[lv3:ralt_switch]", ""), ("us", "")),
            (("de[lv3:ralt_switch]", "nodeadkeys"), ("de", "nodeadkeys")),
            (("us", "default"), ("us", "")),
        ] {
            assert_eq!(
                engine_layout(layout, variant),
                (expected.0.to_string(), expected.1.to_string()),
                "{layout} {variant}"
            );
        }
    }

    type Described = Vec<(String, (String, String))>;

    /// An engine as (name, layout, variant).
    type Engine<'a> = (&'a str, &'a str, &'a str);

    /// Engine descriptions from (name, layout, variant).
    fn described(engines: &[Engine]) -> Described {
        engines
            .iter()
            .map(|(n, l, v)| (n.to_string(), (l.to_string(), v.to_string())))
            .collect()
    }

    /// A file of tests/fixtures/ibus: real component files and engine lists.
    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ibus")
            .join(name)
    }

    /// The layouts and variants of engine descriptions.
    fn layouts(engines: Vec<(String, EngineDesc)>) -> Described {
        engines
            .into_iter()
            .map(|(name, desc)| (name, (desc.layout, desc.variant)))
            .collect()
    }

    /// The engine descriptions a component file gives, once its commands
    /// have run.
    fn component_descriptions(path: &Path) -> Vec<(String, EngineDesc)> {
        let pending = read_component(path, PathState::of(path));
        run_commands(vec![pending]).remove(0).1.engines
    }

    /// The engines a component file gives, once its commands have run.
    fn component_engines(path: &Path) -> Described {
        layouts(component_descriptions(path))
    }

    /// The engines a component file with these contents gives.
    fn engines_of(test: &str, contents: impl AsRef<[u8]>) -> Described {
        let dir = env::temp_dir().join(format!("regolith-inputd-{}-{test}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("component.xml");
        fs::write(&path, contents).unwrap();
        let engines = component_engines(&path);
        fs::remove_dir_all(&dir).unwrap();
        engines
    }

    /// The engine descriptions a component's command gives when it prints
    /// `file`.
    fn printed_descriptions(file: &Path) -> Option<Vec<(String, EngineDesc)>> {
        command_engines(&format!("/bin/cat '{}'", file.display()))
    }

    /// The engines a component's command gives when it prints `file`.
    fn printed(file: &Path) -> Option<Described> {
        printed_descriptions(file).map(layouts)
    }

    #[test]
    fn installed_component_files_give_the_engines_they_spell_out() {
        assert_eq!(
            component_engines(&fixture("ubuntu-26.04/hangul.xml")),
            described(&[("hangul", "kr", "kr104")])
        );
        // Its XML declaration has backslash-escaped quotes.
        assert_eq!(
            component_engines(&fixture("ubuntu-26.04/sunpinyin.xml")),
            described(&[("sunpinyin", "us", "")])
        );
    }

    #[test]
    fn engines_keep_the_label_data_of_their_description() {
        let label = |symbol: &str, language: &str, longname: &str| EngineLabel {
            symbol: symbol.into(),
            language: language.into(),
            longname: longname.into(),
        };
        // A character reference for the symbol, as ibus-hangul writes it.
        assert_eq!(
            component_descriptions(&fixture("ubuntu-26.04/hangul.xml")),
            [(
                "hangul".to_string(),
                EngineDesc::new("kr", "kr104", label("\u{d55c}", "ko", "Hangul"))
            )]
        );
        // A long name with an attribute, as ibus-engine-anthy --xml prints it.
        assert_eq!(
            printed_descriptions(&fixture("fedora-44/anthy-engines.xml")),
            Some(vec![(
                "anthy".to_string(),
                EngineDesc::new("default", "", label("\u{3042}", "ja", "Anthy"))
            )])
        );
        // An engine without a symbol has an empty one.
        assert_eq!(
            component_descriptions(&fixture("ubuntu-26.04/sunpinyin.xml")),
            [(
                "sunpinyin".to_string(),
                EngineDesc::new("us", "", label("", "zh_CN", "SunPinyin"))
            )]
        );
    }

    #[test]
    fn installed_component_files_name_their_commands() {
        let commands = |path: &Path| -> Vec<Option<String>> {
            let pending = read_component(path, PathState::of(path));
            pending.lists.into_iter().map(|l| l.command).collect()
        };
        // A comment comes before its XML declaration.
        assert_eq!(
            commands(&fixture(
                "fedora-44/org.freedesktop.cangjie.ibus.Cangjie.xml"
            )),
            [Some(
                "/usr/libexec/ibus-engine-cangjie --engines-info cangjie".to_string()
            )]
        );
        let keyman = fixture("ubuntu-26.04/keyman.xml");
        assert_eq!(
            commands(&keyman),
            [Some("/usr/libexec/ibus-engine-keyman --xml".to_string())]
        );
        let pending = read_component(&keyman, PathState::of(&keyman));
        let observed: Vec<PathBuf> = pending.observed.into_iter().map(|(p, _)| p).collect();
        assert_eq!(observed.len(), 3);
        assert_eq!(observed[0], Path::new("/usr/share/keyman"));
        assert_eq!(observed[1], Path::new("/usr/local/share/keyman"));
        assert!(observed[2].ends_with(".local/share/keyman"), "{observed:?}");
    }

    #[test]
    fn engine_lists_printed_by_installed_commands_are_read() {
        for (file, expected) in [
            ("fedora-44/anthy-engines.xml", vec![("anthy", "us", "")]),
            ("fedora-44/cangjie-engines.xml", vec![("cangjie", "us", "")]),
            (
                "ubuntu-26.04/libpinyin-engines.xml",
                vec![("libpinyin", "us", ""), ("libbopomofo", "us", "")],
            ),
            (
                "ubuntu-26.04/mozc-engines.xml",
                vec![
                    ("mozc-jp", "us", ""),
                    ("mozc-on", "us", ""),
                    ("mozc-off", "us", ""),
                ],
            ),
        ] {
            assert_eq!(
                printed(&fixture(file)),
                Some(described(&expected)),
                "{file}"
            );
        }
    }

    #[test]
    fn a_command_counts_unless_it_prints_no_engine_list() {
        let component = |command: &str| {
            format!(
                "<component><name>c</name><engines exec=\"{command}\">\
                 <engine><name>spelled-out</name><layout>de</layout></engine>\
                 </engines></component>"
            )
        };
        let anthy = fixture("fedora-44/anthy-engines.xml");
        assert_eq!(
            engines_of(
                "command-prints-engines",
                component(&format!("/bin/cat '{}'", anthy.display()))
            ),
            described(&[("anthy", "us", "")])
        );
        let hangul = fixture("ubuntu-26.04/hangul.xml");
        for (test, command) in [
            (
                "command-prints-a-component",
                format!("/bin/cat '{}'", hangul.display()),
            ),
            ("command-prints-nothing", "/bin/true".to_string()),
            ("command-prints-text", "/bin/echo engines".to_string()),
        ] {
            assert_eq!(
                engines_of(test, component(&command)),
                described(&[("spelled-out", "de", "")]),
                "{command}"
            );
        }
    }

    #[test]
    fn odd_component_files_give_their_engines() {
        let engines =
            |body: &str| format!("<component><name>c</name><engines>{body}</engines></component>");
        let cases: Vec<(&str, String, Vec<Engine>)> = vec![
            (
                "references",
                engines("<engine><name>a&amp;b&lt;&#x3042;&#66;</name><layout>&#106;p</layout></engine>"),
                vec![("a&b<あB", "jp", "")],
            ),
            (
                "cdata",
                engines("<engine><name> x<![CDATA[<y>&]]>z </name><layout><![CDATA[kr]]></layout></engine>"),
                vec![("x<y>&z", "kr", "")],
            ),
            (
                "comments",
                engines(
                    "<!-- <engine><name>hidden</name></engine> -->\
                     <engine><name>a<!-- -- -->b</name><!-- <layout>jp</layout> --></engine>",
                ),
                vec![("ab", "us", "")],
            ),
            (
                "processing-instructions",
                engines("<?pi x?><engine><name>x<?pi?></name><layout>jp</layout></engine>"),
                vec![("x", "jp", "")],
            ),
            (
                "attributes-are-not-elements",
                engines(
                    "<engine name='x' layout='jp'/>\
                     <engine><name>y</name><layout layout='kr'>jp</layout></engine>",
                ),
                vec![("y", "jp", "")],
            ),
            (
                "the-first-element-counts",
                engines("<engine><name>x</name><layout>jp</layout><layout>kr</layout></engine>"),
                vec![("x", "jp", "")],
            ),
            (
                "only-direct-children-count",
                engines(
                    "<group><engine><name>deep</name></engine></group>\
                     <engine><name>top<b>x</b></name><layout_variant>dvorak</layout_variant>\
                     <layout_option>ctrl:nocaps</layout_option></engine>",
                ),
                vec![("top", "us", "dvorak")],
            ),
            (
                "engines-without-a-name-do-not-count",
                engines("<engine><name> </name></engine><engine><name/></engine><engine><layout>de</layout></engine>"),
                vec![],
            ),
            (
                "two-engine-lists",
                "<component><engines><engine><name>a</name></engine></engines>\
                 <engines><engine><name>b</name><layout>de</layout>\
                 <layout_variant>nodeadkeys</layout_variant></engine></engines></component>"
                    .to_string(),
                vec![("a", "us", ""), ("b", "de", "nodeadkeys")],
            ),
            (
                "blanks-and-line-ends",
                format!(
                    "\u{feff}\r\n  <?xml version='1.0'?>\r\n{}\r\n",
                    engines("<engine>\r\n<name>\r\nx\r\n</name><layout> jp\r\n</layout></engine>")
                ),
                vec![("x", "jp", "")],
            ),
            (
                "declarations",
                format!(
                    "<!-- c --><?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\
                     <!DOCTYPE component [<!ELEMENT component ANY>]>{}",
                    engines("<engine><name>x</name></engine>")
                ),
                vec![("x", "us", "")],
            ),
            (
                "not-ascii",
                engines("<engine><name>한국어</name><layout>kr</layout></engine>"),
                vec![("한국어", "kr", "")],
            ),
        ];
        for (test, contents, expected) in cases {
            assert_eq!(engines_of(test, contents), described(&expected), "{test}");
        }
    }

    #[test]
    fn files_that_are_not_well_formed_give_no_engines() {
        let engine = "<engine><name>x</name><layout>jp</layout></engine>";
        for (test, contents) in [
            ("empty", String::new()),
            ("blank", " \n".to_string()),
            ("unclosed", format!("<component><engines>{engine}")),
            (
                "mismatched",
                format!("<component><engines>{engine}</component></engines>"),
            ),
            (
                "unknown-entity",
                format!("<component><engines>{engine}&nbsp;</engines></component>"),
            ),
            (
                "nul-reference",
                format!("<component><engines>{engine}&#0;</engines></component>"),
            ),
            (
                "bare-ampersand",
                format!("<component><engines>{engine}a & b</engines></component>"),
            ),
            (
                "lt-in-text",
                format!("<component><engines>{engine}a < b</engines></component>"),
            ),
            (
                "unquoted-attribute",
                format!("<component><engines exec=/bin/x>{engine}</engines></component>"),
            ),
            (
                "duplicate-attribute",
                format!("<component><engines a='1' a='2'>{engine}</engines></component>"),
            ),
            (
                "unterminated-comment",
                format!("<component><engines>{engine}<!-- </engines></component>"),
            ),
            (
                "unterminated-cdata",
                format!("<component><engines>{engine}<![CDATA[ </engines></component>"),
            ),
            (
                "two-roots",
                format!("<component><engines>{engine}</engines></component><component/>"),
            ),
            (
                "text-around-the-root",
                format!("text<component><engines>{engine}</engines></component>"),
            ),
            (
                "document-type-inside",
                format!("<component><!DOCTYPE c><engines>{engine}</engines></component>"),
            ),
            ("not-a-component", format!("<engines>{engine}</engines>")),
        ] {
            assert_eq!(engines_of(test, contents), described(&[]), "{test}");
        }
        let latin1 =
            b"<component><engines><engine><name>caf\xe9</name></engine></engines></component>";
        assert_eq!(engines_of("not-utf-8", latin1), described(&[]));
    }

    #[test]
    fn commands_give_their_whole_output_whatever_their_exit_status() {
        let output = run_command(
            "/bin/sh -c 'yes engine | head -c 300000; exit 3'",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.len(), 300000);
        assert_eq!(
            run_command("/nonexistent/command", Duration::from_secs(5)),
            None
        );
        assert_eq!(run_command("'unterminated", Duration::from_secs(5)), None);
    }

    #[test]
    fn commands_are_stopped_with_what_they_started() {
        let started = Instant::now();
        // The shell's child keeps the output open after the shell exits.
        let output = run_command(
            "/bin/sh -c 'echo partial; sleep 30 & exit 0'",
            Duration::from_millis(300),
        );
        assert_eq!(output, None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
