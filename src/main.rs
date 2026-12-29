//! NeoDisk: how full each disk is, and what is using the space.
//!
//! Pick a disk or a folder and NeoDisk measures everything in it, then
//! shows the result two ways at once: a list of what is inside, largest
//! first, and a treemap in which each block's area is its size. Click
//! either to go into a folder.
//!
//! What is found is kept, here and between runs, and brought up to date
//! afterwards by reading only the folders that changed.
//!
//! A second tab lists the drives themselves, to mount, unmount, eject or
//! format them. Formatting is offered for external drives only.
//!
//!     cargo run -p neo-disk
//!     cargo run -p neo-disk -- ~/Downloads
//!     cargo run -p neo-disk -- --snapshot target/snapshots
//!     cargo run --release -p neo-disk -- --measure ~

// Release builds on Windows open no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod drives;
mod treemap;

use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use neo::prelude::*;
use neo::frp::{Behavior, Event, Listener, Sink};
use neo::{Inputs, Key, Outputs, Proxy, Reactive, Size};
use neo_desktop::control::{Commands, Effect, Reply};
use neo_desktop::reactive::Shared;
use neo_desktop::fs::human_size;
use neo_desktop::ui::{nav_item, notice, section, split};
use neo_desktop::{Desktop, DesktopMsg};
use neo_index::{scan, store};
use serde_json::{Value, json};

use drives::{Action, Drive, Fs};
use scan::{Entry, Progress};
use treemap::{Item, Treemap};

/// A disk, as the system reports it.
#[derive(Clone, Debug, PartialEq)]
struct Disk {
    name: String,
    mount: PathBuf,
    total: u64,
    free: u64,
    removable: bool,
}

impl Disk {
    fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }
}

/// Whether a mounted volume is one a person thinks of as a disk. Systems
/// mount a good many more for their own purposes.
fn is_a_disk(mount: &Path) -> bool {
    let m = mount.to_string_lossy();
    if cfg!(target_os = "macos") {
        // The startup disk, and whatever is plugged in. The rest under
        // /System/Volumes are parts of the startup disk mounted again.
        m == "/" || m.starts_with("/Volumes/")
    } else if cfg!(windows) {
        true
    } else {
        !["/boot", "/snap", "/run", "/sys", "/proc", "/dev", "/var/lib/docker", "/var/snap"].iter().any(|p| m == *p || m.starts_with(&format!("{p}/")))
    }
}

fn disks() -> Vec<Disk> {
    let mut seen = std::collections::HashSet::new();
    let mut list: Vec<Disk> = sysinfo::Disks::new_with_refreshed_list()
        .iter()
        .filter(|d| d.total_space() > 0 && is_a_disk(d.mount_point()) && seen.insert(d.mount_point().to_path_buf()))
        .map(|d| {
            let name = d.name().to_string_lossy().into_owned();
            let mount = d.mount_point().to_path_buf();
            Disk { name: if name.is_empty() { mount.to_string_lossy().into_owned() } else { name }, mount, total: d.total_space(), free: d.available_space(), removable: d.is_removable() }
        })
        .collect();
    // The startup disk first, then by name.
    list.sort_by(|a, b| (a.mount.parent().is_some(), &a.name).cmp(&(b.mount.parent().is_some(), &b.name)));
    list
}

/// The two things NeoDisk does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    /// What is using the space.
    Usage,
    /// Mounting and formatting.
    Drives,
}

/// The form filled in before a drive is formatted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Form {
    fs: Fs,
    name: String,
    /// The drive's present name, typed out to show it is the one meant.
    confirm: String,
}

/// What puts a file or folder in the Trash. Tests put a recorder here.
type Trasher = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;
/// What carries out commands on drives. Tests put a recorder here.
type Runner = Arc<dyn Fn(&[Vec<String>]) -> Result<String, String> + Send + Sync>;
type Lister = Arc<dyn Fn() -> Result<Vec<Drive>, String> + Send + Sync>;

/// NeoDisk, as it starts: what it shows, and what it reaches the world
/// through.
struct NeoDisk {
    desktop: Desktop,
    tab: Tab,
    usage: Usage,
    drives: DriveTab,
    disks: Vec<Disk>,
    runner: Runner,
    lister: Lister,
    trasher: Trasher,
}

/// Something in the list that may be deleted: where it is, what it is
/// called and how much it holds.
#[derive(Clone, Debug, PartialEq)]
struct Doomed {
    path: PathBuf,
    name: String,
    size: u64,
}

/// Deleting from the list: what is asked about, whether one is going on,
/// and how the last one went. A fold over what is asked and what came of it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Deleting {
    /// What is about to be deleted, once it is said to be.
    asked: Option<Doomed>,
    /// A deletion is going on.
    busy: bool,
    outcome: Option<Result<String, String>>,
}

impl Deleting {
    /// What goes in the Trash when `m` is said.
    fn goes(&self, m: &Msg) -> Option<Doomed> {
        if matches!(m, Msg::Delete) && !self.busy { self.asked.clone() } else { None }
    }

    /// After `m`, with `u` what is showing as it is said.
    fn step(&self, m: &Msg, u: &Usage) -> Deleting {
        let mut d = self.clone();
        match m {
            Msg::AskDelete(i) if !d.busy => {
                if let Some(doomed) = u.doomed(*i) {
                    d.asked = Some(doomed);
                    d.outcome = None;
                }
            }
            // Another folder showing, or another tab, is not where it was asked.
            Msg::KeepIt | Msg::Enter(_) | Msg::Up | Msg::Jump(_) | Msg::Scan(_) | Msg::Chosen(_) | Msg::Tab(_) => d.asked = None,
            Msg::Delete => {
                if d.asked.take().is_some() {
                    d.busy = true;
                }
            }
            Msg::Deleted(how) => {
                d.busy = false;
                d.outcome = Some(how.clone());
            }
            _ => {}
        }
        d
    }
}

/// What the system calls the place deleted things go.
const TRASH: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };

/// What a restart waits for, read after "restarts once": a mount, unmount,
/// eject or format under way, which cut short could leave a drive damaged
/// or half formatted, or something on its way to the Trash. Nothing when
/// neither is. Measuring is not waited for: stopped, it is only done again.
fn restart_hold(drives: &DriveTab, deleting: &Deleting) -> Option<String> {
    if drives.busy.is_some() {
        Some("the disk operation finishes".into())
    } else if deleting.busy {
        Some(format!("the move to the {TRASH} finishes"))
    } else {
        None
    }
}

/// What is known of the disk or folder being measured: a fold over what
/// is asked and what the measuring reports.
#[derive(Clone)]
struct Usage {
    /// The disk or folder being looked at.
    target: Option<PathBuf>,
    /// What was found there.
    tree: Option<Arc<Entry>>,
    /// The way down from the top to the folder showing, as child indices.
    path: Vec<usize>,
    /// The showing folder's contents, laid out for the treemap.
    map: Rc<Vec<Item>>,
    progress: Arc<Progress>,
    running: bool,
    /// Which scan this is, so one that was abandoned is ignored when it ends.
    scan_no: u64,
    started: Instant,
    took: Option<Duration>,
    /// How the result showing was come by.
    how: How,
    /// The index behind the result showing, which the thread bringing it
    /// up to date takes and puts back.
    index: Arc<Mutex<Option<scan::Index>>>,
    /// Where indexes are saved between runs, if they are.
    cache: Option<PathBuf>,
    /// The scan showing was stopped before it finished.
    stopped: bool,
}

/// The Drives tab: what was found, which is showing, and what is being
/// done to it. A fold over what is asked and what the system reports.
#[derive(Clone, Debug, Default, PartialEq)]
struct DriveTab {
    /// The drives found, once looked for.
    drives: Option<Result<Vec<Drive>, String>>,
    listing: bool,
    /// The drive showing, by what the system calls it.
    chosen: Option<String>,
    /// What is being done to a drive just now.
    busy: Option<String>,
    /// How the last thing done to a drive went.
    outcome: Option<Result<String, String>>,
    form: Option<Form>,
}

/// Something to do to a drive, worked out before it is done.
#[derive(Clone)]
struct Plan {
    steps: Vec<Vec<String>>,
    doing: String,
    done: String,
    failed: String,
}

/// How far the measuring has got, read from the scan at each tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counts {
    scan: u64,
    files: u64,
    bytes: u64,
}

#[derive(Clone, Debug)]
enum Msg {
    Scan(PathBuf),
    ChooseFolder,
    /// A folder was chosen in the dialog.
    Chosen(PathBuf),
    Scanned(u64, Arc<Entry>, How),
    /// Measure from nothing, setting aside what is known.
    RescanFully,
    /// Go into the showing folder's child at this index.
    Enter(usize),
    Up,
    /// Go back to this many levels down from the top.
    Jump(usize),
    /// Show the folder on screen in Files.
    Reveal,
    /// Ask whether to delete the thing at this place in the list.
    AskDelete(usize),
    /// Delete what was asked about.
    Delete,
    /// Leave what was asked about where it is.
    KeepIt,
    Deleted(Result<String, String>),
    Rescan,
    Cancel,
    Tab(Tab),
    FindDrives,
    /// `disk.drives.list`: look for the drives, and answer with them.
    ListDrives(Reply),
    Found(Result<Vec<Drive>, String>),
    Pick(String),
    /// Mount, unmount or eject the drive showing.
    Do(Action),
    Done(Result<String, String>),
    AskFormat,
    FormFs(usize),
    FormName(String),
    FormConfirm(String),
    FormCancel,
    /// Format the drive showing as the form says.
    FormGo,
    /// The app is running, with somewhere to send what threads find.
    Started,
    /// The Settings entry and panel every Neo app has.
    Desktop(DesktopMsg),
}

/// How a result was come by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// Everything was read.
    Measured,
    /// What was known was brought up to date by reading this many folders.
    Updated(usize),
    /// Saved from before, this many seconds ago, and not yet checked.
    Saved(u64),
}

/// One piece of measuring, done away from the window.
struct Job {
    no: u64,
    target: PathBuf,
    index: Arc<Mutex<Option<scan::Index>>>,
    cache: Option<PathBuf>,
    progress: Arc<Progress>,
    /// Read everything, whatever is known already.
    fully: bool,
}

impl Job {
    fn run(self, send: &mut dyn FnMut(Msg)) {
        let Job { no, target, index: slot, cache, progress, fully } = self;
        let take = || slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        // What is known: from this run, or saved by an earlier one, which
        // is worth showing at once while it is checked.
        let known = if fully {
            take();
            None
        } else {
            take().or_else(|| {
                let saved = store::load(cache.as_deref()?, &target.canonicalize().unwrap_or_else(|_| target.clone()))?;
                let age = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()).saturating_sub(saved.taken);
                send(Msg::Scanned(no, Arc::new(saved.entry()), How::Saved(age)));
                Some(saved)
            })
        };
        let (index, how) = match known {
            Some(mut index) => {
                let report = scan::refresh(&mut index, &progress);
                (index, if report.full { How::Measured } else { How::Updated(report.reread) })
            }
            None => (scan::scan(&target, scan::Options::default(), &progress), How::Measured),
        };
        let entry = Arc::new(index.entry());
        // Stopped part-way, it is good to look at but not to build on.
        if !progress.cancel.load(Ordering::Relaxed) {
            if let Some(dir) = &cache {
                let _ = store::save(dir, &index);
            }
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(index);
        }
        send(Msg::Scanned(no, entry, how));
    }
}

/// What NeoDisk can be asked to do by name: from a key in its settings
/// file, a hook, or `neo run disk.…`.
fn commands() -> Commands<Msg> {
    Commands::new("neo-disk", "disk")
        .with("measure", "path: path", "Measures the disk or folder at PATH.", |a| Ok(Msg::Scan(std::path::absolute(a.path(0)?).map_err(|e| format!("disk.measure could not find the folder: {e}"))?)))
        .effect(Effect::Read)
        .add("measure.home", "Measures the home folder.", || Msg::Scan(neo_desktop::fs::home_dir()))
        .effect(Effect::Read)
        .add("measure.choose", "Asks which folder to measure, and measures it.", || Msg::ChooseFolder)
        .effect(Effect::Change)
        .add("measure.again", "Brings what is known of the disk or folder showing up to date.", || Msg::Rescan)
        .effect(Effect::Read)
        .add("measure.from-scratch", "Measures the disk or folder showing from nothing, setting aside what is known.", || Msg::RescanFully)
        .effect(Effect::Read)
        .add("measure.stop", "Stops measuring, and shows what was found so far.", || Msg::Cancel)
        .effect(Effect::Change)
        .add("up", "Goes up from the folder showing to the one it is in.", || Msg::Up)
        .effect(Effect::Change)
        .add("top", "Goes back to the top of what was measured.", || Msg::Jump(0))
        .effect(Effect::Change)
        .add("reveal", "Shows the folder showing in Files.", || Msg::Reveal)
        .effect(Effect::Change)
        .add("usage", "Shows what is using the space.", || Msg::Tab(Tab::Usage))
        .effect(Effect::Change)
        .add("drives", "Shows the drives, to mount, unmount, eject or format them.", || Msg::Tab(Tab::Drives))
        .effect(Effect::Change)
        .add("drives.find", "Looks for drives again.", || Msg::FindDrives)
        .effect(Effect::Read)
        .query("drives.list", "", &format!("list {DRIVE}"), "Looks for drives again, and answers with them: sizes in bytes, and where each is mounted if it is.", |_, reply| Ok(Msg::ListDrives(reply)))
        .effect(Effect::Read)
        .with("drive.pick", "id: text", "Shows the drive the system calls ID, such as disk4s1 or /dev/sdb1.", |a| Ok(Msg::Pick(a.text(0)?)))
        .effect(Effect::Change)
        .add("drive.mount", "Mounts the drive showing.", || Msg::Do(Action::Mount))
        .effect(Effect::Change)
        .add("drive.unmount", "Unmounts the drive showing.", || Msg::Do(Action::Unmount))
        .effect(Effect::Change)
        .add("drive.eject", "Unmounts everything on the drive showing, so that it can be unplugged.", || Msg::Do(Action::Eject))
        .effect(Effect::Change)
        // Only opens the form, which asks for the drive's name to be typed
        // before anything is erased; but what it is for can't be undone.
        .add("drive.format", "Opens the form to format the drive showing, which asks for its name to be typed before anything is erased.", || Msg::AskFormat)
        .effect(Effect::Outward)
        .add("drive.format.cancel", "Puts the form to format a drive away.", || Msg::FormCancel)
        .effect(Effect::Change)
        .event("deleted", "ok: bool, message: text", "Something in the list was moved to the Trash or the Recycle Bin, or could not be.")
        .event("measure-started", "path: path", "Measuring a disk or folder began.")
        .event("measured", "path?: path, size: integer, files: integer, how: measured|updated|stopped", "Measuring a disk or folder finished, or was stopped; how is measured, updated or stopped.")
        .event("drive-done", "drive?: text, message: text", "A drive was mounted, unmounted, ejected or formatted.")
        .event("drive-failed", "drive?: text, message: text", "Mounting, unmounting, ejecting or formatting a drive went wrong.")
        .desktop(Msg::Desktop)
}

/// A drive, as `disk.drives.list` answers.
const DRIVE: &str = "{id: text, parent: text, name: text, size: integer, fs: text, mount?: path, external: bool, startup: bool, whole: bool}";

fn drive_json(d: &Drive) -> Value {
    json!({ "id": d.id, "parent": d.parent, "name": d.name, "size": d.size, "fs": d.fs, "mount": d.mount, "external": d.external, "startup": d.startup, "whole": d.whole })
}

/// How many rows the list shows; a folder with more says how many more.
const ROWS: usize = 200;

/// How long ago, roughly.
fn ago(secs: u64) -> String {
    let (n, unit) = match secs {
        0..60 => return "a moment ago".into(),
        60..3600 => (secs / 60, "minute"),
        3600..86_400 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

impl NeoDisk {
    fn new() -> Self {
        Self {
            desktop: Desktop::load(),
            tab: Tab::Usage,
            usage: Usage::new(),
            drives: DriveTab::default(),
            disks: disks(),
            // Nothing a test does may reach a real drive.
            runner: if cfg!(test) { Arc::new(|steps| panic!("a test tried to run {steps:?}")) } else { Arc::new(drives::run) },
            lister: Arc::new(drives::list),
            trasher: Arc::new(|path| neo_desktop::fs::move_to_trash(path).map(drop).map_err(|e| e.to_string())),
        }
    }
}

impl Usage {
    fn new() -> Self {
        Self {
            target: None,
            tree: None,
            path: vec![],
            map: Rc::new(vec![]),
            progress: Arc::default(),
            running: false,
            scan_no: 0,
            started: Instant::now(),
            took: None,
            how: How::Measured,
            index: Arc::default(),
            // Tests keep nothing on this computer unless they say where.
            cache: (!cfg!(test)).then(store::folder),
            stopped: false,
        }
    }

    /// The folder showing.
    fn current(&self) -> Option<&Entry> {
        self.tree.as_ref()?.at(&self.path)
    }

    /// Where the showing folder is on disk.
    fn folder_path(&self) -> Option<PathBuf> {
        let mut path = self.target.clone()?;
        let mut entry = self.tree.as_deref()?;
        for i in &self.path {
            entry = entry.children.get(*i)?;
            path.push(&entry.name);
        }
        Some(path)
    }

    /// The thing at place `i` in the folder showing, if it can be deleted:
    /// not a group of small things, which is many things.
    fn doomed(&self, i: usize) -> Option<Doomed> {
        let c = self.current()?.children.get(i).filter(|c| !c.group)?;
        Some(Doomed { path: self.folder_path()?.join(&c.name), name: c.name.clone(), size: c.size })
    }

    fn show(&mut self, path: Vec<usize>) {
        self.path = path;
        self.map = Rc::new(self.current().map(treemap::items).unwrap_or_default());
    }

    /// The names of the folders gone into, from the top down.
    fn names(&self) -> Vec<String> {
        let mut names = vec![];
        let mut at = self.tree.as_deref();
        for i in &self.path {
            at = at.and_then(|e| e.children.get(*i));
            names.extend(at.map(|e| e.name.clone()));
        }
        names
    }

    /// What `m` asks to be measured, and whether from nothing: a disk or
    /// folder picked, the one showing again, or one given on the command
    /// line once there is somewhere to report to.
    fn begins(&self, m: &Msg) -> Option<(PathBuf, bool)> {
        match m {
            Msg::Scan(target) | Msg::Chosen(target) => Some((target.clone(), false)),
            Msg::Rescan | Msg::RescanFully if !self.running => self.target.clone().map(|t| (t, matches!(m, Msg::RescanFully))),
            // Measured again once something has gone, which with what is
            // kept of the last time is quick; and begun afresh if it was
            // going on, as it may have counted what is no longer there.
            Msg::Deleted(Ok(_)) => self.target.clone().map(|t| (t, false)),
            Msg::Started if self.tree.is_none() => self.target.clone().map(|t| (t, false)),
            _ => None,
        }
    }

    /// Whether `m` is the scan showing reporting it has finished, and if
    /// so how, as `measured` says it.
    fn finishes(&self, m: &Msg) -> Option<&'static str> {
        match m {
            Msg::Scanned(no, _, how) if *no == self.scan_no && !matches!(how, How::Saved(_)) => Some(if self.progress.cancel.load(Ordering::Relaxed) {
                "stopped"
            } else if matches!(how, How::Updated(_)) {
                "updated"
            } else {
                "measured"
            }),
            _ => None,
        }
    }

    /// What is known after `m`.
    fn step(&self, m: &Msg) -> Usage {
        let mut u = self.clone();
        if let Some((target, fully)) = self.begins(m) {
            if fully {
                u.tree = None;
                u.took = None;
                u.show(vec![]);
            }
            // The scan that was going is told to stop where it is begun.
            u.progress = Arc::default();
            u.scan_no += 1;
            u.stopped = false;
            u.started = Instant::now();
            if u.target.as_ref() != Some(&target) {
                u.index = Arc::default();
                u.tree = None;
                u.took = None;
                u.show(vec![]);
            }
            u.target = Some(target);
            u.running = true;
            return u;
        }
        match m {
            Msg::Scanned(no, tree, how) => {
                // A scan that was replaced by another has nothing to show.
                if *no != u.scan_no {
                    return u;
                }
                // A saved result is shown while the checking goes on.
                if !matches!(how, How::Saved(_)) {
                    u.stopped = u.progress.cancel.load(Ordering::Relaxed);
                    u.running = false;
                    u.took = Some(u.started.elapsed());
                }
                u.how = *how;
                // Stay in the folder showing, as far down as it still goes.
                let names = u.names();
                u.tree = Some(tree.clone());
                let mut path = vec![];
                let mut at = u.tree.as_deref();
                for name in names {
                    let Some(i) = at.and_then(|e| e.children.iter().position(|c| c.dir && !c.group && c.name == name && !c.children.is_empty())) else { break };
                    path.push(i);
                    at = at.and_then(|e| e.children.get(i));
                }
                u.show(path);
            }
            Msg::Enter(i) => {
                if u.current().and_then(|c| c.children.get(*i)).is_some_and(|c| c.dir && !c.children.is_empty()) {
                    let mut path = u.path.clone();
                    path.push(*i);
                    u.show(path);
                }
            }
            Msg::Up => {
                let mut path = u.path.clone();
                if path.pop().is_some() {
                    u.show(path);
                }
            }
            Msg::Jump(depth) => {
                let mut path = u.path.clone();
                path.truncate(*depth);
                u.show(path);
            }
            _ => {}
        }
        u
    }

    /// The work of measuring as `begins` asked, for a thread to do.
    fn job(&self, fully: bool) -> Option<Job> {
        Some(Job { no: self.scan_no, target: self.target.clone()?, index: self.index.clone(), cache: self.cache.clone(), progress: self.progress.clone(), fully })
    }
}

impl DriveTab {
    fn drive(&self) -> Option<&Drive> {
        let id = self.chosen.as_deref()?;
        self.drives.as_ref()?.as_ref().ok()?.iter().find(|d| d.id == id)
    }

    /// Whether `m` has the drives looked for again: opening the tab the
    /// first time, asking, or a drive having changed.
    fn finds(&self, m: &Msg) -> bool {
        !self.listing
            && match m {
                Msg::FindDrives | Msg::ListDrives(_) | Msg::Done(_) => true,
                Msg::Tab(Tab::Drives) => self.drives.is_none(),
                _ => false,
            }
    }

    /// What `action` on the drive showing comes to, or why it can't be done.
    fn plan(&self, action: &Action) -> Option<Result<Plan, String>> {
        let d = self.drive()?;
        let title = d.title().to_owned();
        let steps = match drives::commands(d, action) {
            Ok(steps) => steps,
            Err(why) => return Some(Err(why)),
        };
        let (doing, done, failed) = match action {
            Action::Mount => (format!("Mounting {title}…"), format!("{title} is mounted."), "mount"),
            Action::Unmount => (format!("Unmounting {title}…"), format!("{title} is unmounted."), "unmount"),
            Action::Eject => (format!("Ejecting {title}…"), format!("{title} can be unplugged now."), "eject"),
            Action::Format { fs, name } => (format!("Formatting {title}…"), format!("{title} was erased. It is now {}, formatted as {}.", fs.label(name).unwrap_or_default(), fs.name()), "format"),
        };
        Some(Ok(Plan { steps, doing, done, failed: format!("Could not {failed} {title}") }))
    }

    /// What `m` asks to be done to the drive showing, if anything: a
    /// mount, unmount or eject, or a format through the form once it is
    /// filled in. One thing at a time.
    fn acts(&self, m: &Msg) -> Option<Result<Plan, String>> {
        if self.busy.is_some() {
            return None;
        }
        match m {
            // Formatting goes through the form and its confirmation only.
            Msg::Do(action) if !matches!(action, Action::Format { .. }) => self.plan(action),
            Msg::FormGo if self.form_problem().is_none() => {
                let form = self.form.clone()?;
                self.plan(&Action::Format { fs: form.fs, name: form.name })
            }
            _ => None,
        }
    }

    /// Whether the form is filled in well enough to go ahead, and if not, why.
    fn form_problem(&self) -> Option<String> {
        let (d, form) = (self.drive()?, self.form.as_ref()?);
        if let Err(why) = form.fs.label(&form.name) {
            return Some(why);
        }
        (form.confirm.trim() != d.title()).then(|| format!("Type {} to confirm.", d.title()))
    }

    /// The tab after `m`.
    fn step(&self, m: &Msg) -> DriveTab {
        let mut t = self.clone();
        if self.finds(m) {
            t.listing = true;
        }
        match self.acts(m) {
            Some(Ok(plan)) => {
                t.busy = Some(plan.doing);
                t.outcome = None;
                t.form = None;
                return t;
            }
            Some(Err(why)) => {
                t.outcome = Some(Err(why));
                return t;
            }
            None => {}
        }
        match m {
            Msg::Found(found) => {
                t.listing = false;
                // Keep the drive showing if it is still there; otherwise
                // the first that is plugged in, or failing that the first.
                if let Ok(list) = found
                    && !list.iter().any(|d| Some(d.id.as_str()) == t.chosen.as_deref())
                {
                    t.chosen = list.iter().find(|d| d.external).or(list.first()).map(|d| d.id.clone());
                    t.form = None;
                }
                t.drives = Some(found.clone());
            }
            Msg::Pick(id) => {
                if t.chosen.as_deref() != Some(id.as_str()) {
                    t.chosen = Some(id.clone());
                    t.form = None;
                    t.outcome = None;
                }
            }
            Msg::Done(outcome) => {
                t.busy = None;
                t.outcome = Some(outcome.clone());
            }
            Msg::AskFormat => {
                if let Some(d) = t.drive().filter(|d| drives::format_refusal(d).is_none())
                    && let Some(fs) = Fs::available().first()
                {
                    t.form = Some(Form { fs: *fs, name: if d.name.is_empty() { "Untitled".into() } else { d.name.clone() }, confirm: String::new() });
                }
            }
            Msg::FormFs(i) => {
                if let (Some(form), Some(fs)) = (&mut t.form, Fs::available().get(*i)) {
                    form.fs = *fs;
                }
            }
            Msg::FormName(name) => {
                if let Some(form) = &mut t.form {
                    form.name = name.clone();
                }
            }
            Msg::FormConfirm(typed) => {
                if let Some(form) = &mut t.form {
                    form.confirm = typed.clone();
                }
            }
            // The tab again, while in it, leaves what was being set for a drive.
            Msg::FormCancel | Msg::Tab(Tab::Drives) => t.form = None,
            _ => {}
        }
        t
    }
}

/// Where what a thread finds is sent: the app's proxy once it has one,
/// and otherwise back into the network once the work is done.
#[derive(Clone)]
struct Back {
    proxy: Behavior<Option<Proxy<Msg>>>,
    sink: Sink<Msg>,
}

impl Back {
    /// Does `work` on a thread of its own, sending on what it says.
    fn spawn(&self, work: impl FnOnce(&mut dyn FnMut(Msg)) + Send + 'static) {
        match self.proxy.sample() {
            Some(proxy) => {
                std::thread::spawn(move || {
                    work(&mut |m| {
                        proxy.send(m);
                    })
                });
            }
            None => {
                let mut said = vec![];
                work(&mut |m| said.push(m));
                said.into_iter().for_each(|m| self.sink.send(m));
            }
        }
    }
}

/// What a running NeoDisk shows, for tests to look at.
#[cfg_attr(not(test), allow(dead_code))]
struct Running {
    /// The network's listeners, which go when the app does.
    _keep: Vec<Listener>,
    tab: Behavior<Tab>,
    usage: Behavior<Usage>,
    drives: Behavior<DriveTab>,
    deleting: Behavior<Deleting>,
    disks: Behavior<Vec<Disk>>,
    title: Behavior<String>,
    menus: Behavior<Vec<Menu<Msg>>>,
    shared: Shared<Msg>,
}

impl Reactive for NeoDisk {
    type Message = Msg;
    type Handle = Running;

    fn build(self, io: Inputs<Msg>) -> (Outputs<Msg>, Running) {
        // The network's listeners, kept for as long as the app runs.
        let mut keep: Vec<Listener> = vec![];
        let shared = Shared::with(&io, self.desktop, commands(), io.ui.filter_map(|m| if let Msg::Desktop(d) = m { Some(d) } else { None }));
        let back = Back { proxy: io.started.map(Some).hold(None), sink: Sink::new() };
        // What is asked and what threads report, and the moment the app
        // starts, which a folder given on the command line waits for.
        let msgs = io.ui.merge(&back.sink.event()).merge(&io.started.map(|_| Msg::Started));

        let tab = msgs
            .filter_map(|m| match m {
                Msg::Tab(t) => Some(t),
                // Measuring a disk or folder picked goes back to the usage tab.
                Msg::Scan(_) => Some(Tab::Usage),
                _ => None,
            })
            .hold(self.tab);
        // The tab one is in, chosen again, goes back to its top: out of the
        // folders gone into.
        let msgs = msgs.snapshot(&tab, |m, tab| if matches!(m, Msg::Tab(Tab::Usage)) && tab == Tab::Usage { Msg::Jump(0) } else { m });
        let usage = msgs.fold(self.usage, |u, m| u.step(&m));
        let drives = msgs.fold(self.drives, |d, m| d.step(&m));
        let deleting = msgs.snapshot(&usage, |m, u| (m, u)).fold(Deleting::default(), |d, (m, u)| d.step(&m, &u));

        // Measuring, on a thread of its own: the scan that was going is
        // told to stop, and the new one reports back as `Scanned`.
        let begun = msgs.snapshot(&usage, |m, u| u.begins(&m).map(|(target, fully)| (u.progress.clone(), target, fully))).filter_map(|b| b);
        {
            let (usage, back) = (usage.clone(), back.clone());
            keep.push(begun
                .listen(move |(abandoned, _, fully)| {
                    abandoned.cancel.store(true, Ordering::Relaxed);
                    // Effects run once the transaction has committed: this
                    // is the scan just begun.
                    if let Some(job) = usage.sample().job(fully) {
                        back.spawn(move |send| job.run(send));
                    }
                })
                );
        }
        keep.push(msgs.filter(|m| matches!(m, Msg::Cancel)).snapshot(&usage, |_, u| u.progress.clone()).listen(|p| p.cancel.store(true, Ordering::Relaxed)));
        shared.emit(&begun, "measure-started", |(_, target, _)| json!({ "path": target.to_string_lossy() }));
        let finished = msgs
            .snapshot(&usage, |m, u| match (&m, u.finishes(&m)) {
                (Msg::Scanned(_, tree, _), Some(how)) => Some((u.target.as_deref().map(|t| t.to_string_lossy().into_owned()), tree.size, tree.files, how)),
                _ => None,
            })
            .filter_map(|f| f);
        shared.emit(&finished, "measured", |(path, size, files, how)| json!({ "path": path, "size": size, "files": files, "how": how }));

        // How far the measuring has got, read while it goes on.
        let ticks = Event::every(Duration::from_millis(120)).gate(&usage.map(|u| u.running));
        let counts = ticks.snapshot(&usage, |_, u| Counts { scan: u.scan_no, files: u.progress.files.load(Ordering::Relaxed), bytes: u.progress.bytes.load(Ordering::Relaxed) }).hold(Counts::default());

        // The drives, looked for and acted on away from the window.
        {
            let (lister, back) = (self.lister.clone(), back.clone());
            keep.push(msgs.snapshot(&drives, |m, d| d.finds(&m))
                .filter(|f| *f)
                .listen(move |_| {
                    let lister = lister.clone();
                    back.spawn(move |send| send(Msg::Found(lister())));
                })
                );
        }
        {
            let (runner, back) = (self.runner.clone(), back.clone());
            keep.push(msgs.snapshot(&drives, |m, d| d.acts(&m).and_then(Result::ok))
                .filter_map(|p| p)
                .listen(move |plan: Plan| {
                    let runner = runner.clone();
                    back.spawn(move |send| send(Msg::Done(runner(&plan.steps).map(|_| plan.done).map_err(|why| format!("{}: {why}", plan.failed)))));
                })
                );
        }
        // `disk.drives.list`, answered when the drives it looked for are found.
        {
            let waiting: Rc<RefCell<Vec<Reply>>> = Rc::default();
            keep.push(msgs.listen(move |m| match m {
                Msg::ListDrives(reply) => waiting.borrow_mut().push(reply),
                Msg::Found(found) => {
                    for reply in waiting.borrow_mut().drain(..) {
                        match &found {
                            Ok(list) => reply.send(json!(list.iter().map(drive_json).collect::<Vec<_>>())),
                            Err(why) => reply.fail(why.clone()),
                        }
                    }
                }
                _ => {}
            }));
        }
        let done = msgs.snapshot(&drives, |m, d| if let Msg::Done(outcome) = m { Some((d.drive().map(|d| d.id.clone()), outcome)) } else { None }).filter_map(|d| d);
        shared.emit(&done.filter(|(_, o)| o.is_ok()), "drive-done", |(drive, o)| json!({ "drive": drive, "message": o.unwrap_or_default() }));
        shared.emit(&done.filter(|(_, o)| o.is_err()), "drive-failed", |(drive, o)| json!({ "drive": drive, "message": o.err().unwrap_or_default() }));

        // To the Recycle Bin or the Trash, from which it can be had back.
        {
            let (trasher, back) = (self.trasher.clone(), back.clone());
            keep.push(msgs.snapshot(&deleting, |m, d| d.goes(&m)).filter_map(|d| d).listen(move |Doomed { path, name, size }| {
                let trasher = trasher.clone();
                back.spawn(move |send| {
                    send(Msg::Deleted(match trasher(&path) {
                        Ok(()) => Ok(format!("Moved {name} ({}) to the {TRASH}.", human_size(size))),
                        Err(e) => Err(format!("{name} was not deleted: {e}")),
                    }))
                });
            }));
        }
        let deleted = msgs.filter_map(|m| if let Msg::Deleted(how) = m { Some(how) } else { None });

        // Restarting now would cut short what is being done to a drive, or
        // a deletion: a restart asked for, here or from NeoToolbox, waits
        // for it. Set once each message has committed, so it always matches
        // what is under way.
        {
            let (drives, deleting) = (drives.clone(), deleting.clone());
            keep.push(msgs.listen(move |_| neo_desktop::update::hold_restart(restart_hold(&drives.sample(), &deleting.sample()).as_deref())));
        }
        shared.emit(&deleted, "deleted", |how| json!({ "ok": how.is_ok(), "message": how.unwrap_or_else(|why| why) }));

        // The disks are read again when a drive has changed and when a scan
        // has finished, as either may have changed them.
        let disks = msgs
            .snapshot(&usage, |m, u| matches!(m, Msg::Done(_) | Msg::Deleted(Ok(_))) || matches!(&m, Msg::Scanned(no, ..) if *no == u.scan_no))
            .filter(|changed| *changed)
            .map(|_| disks())
            .hold(self.disks);

        // Choosing a folder and showing one in Files happen outside.
        {
            let back = back.clone();
            keep.push(msgs.filter(|m| matches!(m, Msg::ChooseFolder))
                .listen(move |_| {
                    if let Some(dir) = rfd::FileDialog::new().set_title("Measure Folder").pick_folder() {
                        back.sink.send(Msg::Chosen(dir));
                    }
                })
                );
        }
        keep.push(msgs.filter(|m| matches!(m, Msg::Reveal))
            .snapshot(&usage, |_, u| u.folder_path())
            .listen(|path| {
                if let Some(path) = path {
                    let _ = neo_desktop::fs::reveal(&path);
                }
            })
            );

        let look = tab.zip(&usage, |tab, u| (tab, u)).zip(&drives, |(tab, u), d| (tab, u, d)).zip(&disks, |(tab, u, d), disks| (tab, u, d, disks)).zip(&counts.zip(&deleting, |c, x| (c, x)), |(tab, u, d, disks), (counts, deleting)| Look { tab, u, d, disks, counts, deleting });
        let content = look.map(|l| l.content());
        let mut out = Outputs::new(shared.with_settings(&content, "NeoDisk Settings", Msg::Desktop));
        let title = look.map(|l| l.title());
        let menus = look.map(|l| l.menus());
        out.title = title.clone();
        out.menus = menus.clone();
        out.window = WindowSettings { size: Size::new(1180.0, 740.0), min_size: Some(Size::new(820.0, 480.0)), app_id: Some("org.neo.Disk".into()), ..Default::default() };
        out.on_key = shared.on_key(|_| None);
        shared.dress(&mut out, &io, Msg::Desktop);
        (out, Running { _keep: keep, tab, usage, drives, deleting, disks, title, menus, shared })
    }
}

/// Everything the window shows, read together.
#[derive(Clone)]
struct Look {
    tab: Tab,
    u: Usage,
    d: DriveTab,
    disks: Vec<Disk>,
    counts: Counts,
    deleting: Deleting,
}

impl Look {
    /// How far the scan showing has got: files and bytes so far.
    fn counted(&self) -> (u64, u64) {
        if self.counts.scan == self.u.scan_no { (self.counts.files, self.counts.bytes) } else { (0, 0) }
    }

    fn title(&self) -> String {
        match &self.u.target {
            _ if self.tab == Tab::Drives => "Drives · NeoDisk".into(),
            Some(t) => format!("{} · NeoDisk", t.display()),
            None => "NeoDisk".into(),
        }
    }

    fn menus(&self) -> Vec<Menu<Msg>> {
        let showing = self.u.tree.is_some();
        vec![
            Menu::new("File")
                .push(MenuEntry::new("Measure Folder…", Msg::ChooseFolder).shortcut(Shortcut::command("o")))
                .push(MenuEntry::new("Measure Again", Msg::Rescan).shortcut(Shortcut::command("r")).enabled(self.u.target.is_some() && !self.u.running))
                .push(MenuEntry::new("Measure from Scratch", Msg::RescanFully).shortcut(Shortcut::command("r").shift()).enabled(self.u.target.is_some() && !self.u.running))
                .separator()
                .push(MenuEntry::new("Show in Files", Msg::Reveal).enabled(showing)),
            Menu::new("View").push(MenuEntry::new("Usage", Msg::Tab(Tab::Usage)).shortcut(Shortcut::command("1"))).push(MenuEntry::new("Drives", Msg::Tab(Tab::Drives)).shortcut(Shortcut::command("2"))).separator().push(MenuEntry::new("Look for Drives Again", Msg::FindDrives).enabled(self.tab == Tab::Drives && !self.d.listing)),
            Menu::new("Go").push(MenuEntry::new("Up", Msg::Up).shortcut(Shortcut { key: Key::Up, shift: false, alt: false }).enabled(showing && !self.u.path.is_empty())),
        ]
    }

    /// The window's content, which the settings panel goes over.
    fn content(&self) -> Element<Msg> {
        let main = if self.tab == Tab::Drives {
            self.drives_view()
        } else if self.u.running && self.u.tree.is_none() {
            self.scanning()
        } else {
            match self.u.current() {
                Some(here) => self.breakdown(here),
                None => self.welcome(),
            }
        };
        split(self.sidebar(), main)
    }

    fn sidebar(&self) -> Element<Msg> {
        let tabs = segmented(["Usage", "Drives"], Some(self.tab as usize), |i| Msg::Tab(if i == 0 { Tab::Usage } else { Tab::Drives })).width(Length::Fill);
        let mut side = column().spacing(2.0).width(Length::Fill).push(container(tabs).padding([2.0, 4.0]).width(Length::Fill));
        if self.tab == Tab::Drives {
            return scrollable(self.drive_list(side)).into();
        }
        side = side.push(section("Disks"));
        for d in &self.disks {
            let share = if d.total > 0 { d.used() as f32 / d.total as f32 } else { 0.0 };
            let label = column()
                .spacing(5.0)
                .width(Length::Fill)
                .push(row().spacing(8.0).align(Align::Center).push(icon(if d.removable { icons::USB } else { icons::HARD_DRIVE }).size(16.0)).push(text(d.name.clone()).role(TextRole::Strong).no_wrap()))
                .push(progress_bar(share).height(6.0).tone(if share > 0.9 { Tone::Bad } else { Tone::Accent }))
                .push(text(format!("{} used of {}", human_size(d.used()), human_size(d.total))).role(TextRole::Caption).tone(Tone::Muted))
                .push(text(format!("{} free", human_size(d.free))).role(TextRole::Caption).tone(Tone::Muted));
            side = side.push(Button::new(label).kind(ButtonKind::Ghost).selected(self.u.target.as_deref() == Some(d.mount.as_path())).width(Length::Fill).align_x(Align::Start).padding([10.0, 9.0]).on_press(Msg::Scan(d.mount.clone())));
        }
        let home = neo_desktop::fs::home_dir();
        side = side.push(section("Folders")).push(nav_item(icons::HOUSE, "Home", self.u.target.as_deref() == Some(home.as_path()), Msg::Scan(home))).push(nav_item(icons::FOLDER_SEARCH, "Choose Folder…", false, Msg::ChooseFolder));
        scrollable(side).into()
    }

    fn welcome(&self) -> Element<Msg> {
        container(column().spacing(8.0).align(Align::Center).push(icon(icons::CHART_PIE).size(42.0).tone(Tone::Faint)).push(text("See what is using the space").role(TextRole::Title).tone(Tone::Muted)).push(text("Choose a disk or a folder on the left, and NeoDisk measures everything in it.").role(TextRole::Caption).tone(Tone::Faint))).center().width(Length::Fill).height(Length::Fill).into()
    }

    fn scanning(&self) -> Element<Msg> {
        let (files, bytes) = self.counted();
        let name = self.u.target.as_deref().map(|t| t.display().to_string()).unwrap_or_default();
        let mut col = column().spacing(10.0).align(Align::Center).push(icon(icons::FOLDER_SEARCH).size(40.0).tone(Tone::Accent)).push(text(format!("Measuring {name}")).role(TextRole::Title).no_wrap()).push(text(format!("{files} files, {} so far", human_size(bytes))).mono().role(TextRole::Caption).tone(Tone::Muted));
        // For a whole disk the amount in use says how far there is to go.
        if let Some(d) = self.disks.iter().find(|d| Some(d.mount.as_path()) == self.u.target.as_deref()).filter(|d| d.used() > 0) {
            col = col.push(container(progress_bar((bytes as f32 / d.used() as f32).min(1.0)).height(6.0)).width(320.0));
        }
        col = col.push(Space::new(0.0, 4.0)).push(button("Stop").on_press(Msg::Cancel));
        container(col).center().width(Length::Fill).height(Length::Fill).into()
    }

    fn breakdown(&self, here: &Entry) -> Element<Msg> {
        let tree = self.u.tree.as_deref().expect("there is a folder showing");
        // The way here, each step a place to go back to.
        let top = self.u.target.as_deref().map(|t| t.display().to_string()).unwrap_or_default();
        let mut crumbs = row().spacing(2.0).align(Align::Center).push(Button::new(text(top).role(TextRole::Strong).no_wrap()).kind(ButtonKind::Ghost).padding([8.0, 4.0]).radius(6.0).on_press(Msg::Jump(0)));
        let mut at = tree;
        for (depth, i) in self.u.path.iter().enumerate() {
            at = &at.children[*i];
            crumbs = crumbs.push(icon(icons::CHEVRON_RIGHT).size(13.0).tone(Tone::Faint)).push(Button::new(text(at.name.clone()).role(TextRole::Strong).no_wrap()).kind(ButtonKind::Ghost).padding([8.0, 4.0]).radius(6.0).on_press(Msg::Jump(depth + 1)));
        }
        let header = row()
            .spacing(8.0)
            .align(Align::Center)
            .width(Length::Fill)
            .push(icon_button(icons::ARROW_UP, 30.0).kind(ButtonKind::Ghost).on_press_maybe((!self.u.path.is_empty()).then_some(Msg::Up)))
            .push(container(crumbs).width(Length::Fill))
            .push(text(human_size(here.size)).role(TextRole::Title).mono())
            .push(button("Show in Files").on_press(Msg::Reveal))
            .push(icon_button(icons::REFRESH_CW, 30.0).kind(ButtonKind::Ghost).on_press(Msg::Rescan));
        let mut note = format!("{} files", here.files);
        let took = self.u.took.map_or(0.0, |t| t.as_secs_f32());
        match self.u.how {
            How::Saved(age) => note.push_str(&format!("  ·  as it was {}", ago(age))),
            How::Measured if self.u.took.is_some() => note.push_str(&format!("  ·  measured in {took:.1} s")),
            How::Updated(0) => note.push_str(&format!("  ·  nothing has changed, checked in {took:.1} s")),
            How::Updated(n) => note.push_str(&format!("  ·  brought up to date in {took:.1} s by reading {n} folder{} again", if n == 1 { "" } else { "s" })),
            How::Measured => {}
        }
        if self.u.running {
            note.push_str(&format!("  ·  checking for changes… {} files read", self.counted().0));
        }
        if self.u.stopped {
            note.push_str("  ·  stopped early, so this is not everything");
        }

        let mut list = column().spacing(1.0).width(Length::Fill);
        // Said before anything is deleted, and what became of it after.
        if let Some(Doomed { name, size, .. }) = &self.deleting.asked {
            let ask = column()
                .spacing(8.0)
                .width(Length::Fill)
                .push(text(format!("Move {name} ({}) to the {TRASH}?", human_size(*size))).role(TextRole::Strong).width(Length::Fill))
                .push(text(format!("It can be had back from the {TRASH} until that is emptied.")).role(TextRole::Caption).tone(Tone::Muted).width(Length::Fill))
                .push(row().spacing(8.0).push(Space::fill_x()).push(button("Keep it").on_press(Msg::KeepIt)).push(Button::new(text("Delete")).kind(ButtonKind::Accent).on_press(Msg::Delete)));
            list = list.push(container(ask).surface(Surface::Well).radius(10.0).padding(12.0).width(Length::Fill)).push(Space::new(0.0, 6.0));
        } else if self.deleting.busy {
            list = list.push(notice(Tone::Accent, "Deleting…")).push(Space::new(0.0, 6.0));
        } else if let Some(how) = &self.deleting.outcome {
            let said = match how {
                Ok(said) => notice(Tone::Good, said.clone()),
                Err(why) => notice(Tone::Bad, why.clone()),
            };
            list = list.push(said).push(Space::new(0.0, 6.0));
        }
        for (i, c) in here.children.iter().take(ROWS).enumerate() {
            let share = if here.size > 0 { c.size as f32 / here.size as f32 } else { 0.0 };
            let glyph = if c.group {
                icons::LAYERS
            } else if c.dir {
                icons::FOLDER
            } else {
                icons::FILE
            };
            let size = if c.denied { "can't be read".to_owned() } else { human_size(c.size) };
            let line = row()
                .spacing(8.0)
                .align(Align::Center)
                .width(Length::Fill)
                .push(icon(glyph).size(15.0).tone(if c.dir { Tone::Accent } else { Tone::Muted }))
                .push(text(c.name.clone()).no_wrap().width(Length::Fill))
                .push(text(size).mono().role(TextRole::Caption).tone(if c.denied { Tone::Warn } else { Tone::Muted }))
                .push(text(format!("{:>5.1}%", share * 100.0)).mono().role(TextRole::Caption).tone(Tone::Faint));
            let opens = c.dir && !c.children.is_empty();
            let entry = Button::new(column().spacing(5.0).width(Length::Fill).push(line).push(progress_bar(share).height(3.0))).kind(ButtonKind::Ghost).width(Length::Fill).padding([8.0, 7.0]).radius(6.0).on_press_maybe(opens.then_some(Msg::Enter(i)));
            // Anything but a group of small things can be deleted.
            let delete = icon_button(icons::TRASH_2, 28.0).kind(ButtonKind::Ghost).on_press_maybe((!c.group && !self.deleting.busy && self.deleting.asked.is_none()).then_some(Msg::AskDelete(i)));
            list = list.push(row().spacing(2.0).align(Align::Center).width(Length::Fill).push(entry).push(delete));
        }
        if here.children.len() > ROWS {
            let rest: u64 = here.children[ROWS..].iter().map(|c| c.size).sum();
            list = list.push(container(text(format!("and {} more, {} together", here.children.len() - ROWS, human_size(rest))).role(TextRole::Caption).tone(Tone::Muted)).padding([8.0, 8.0]));
        }
        if here.children.is_empty() {
            list = list.push(container(text(if here.denied { "This folder can't be read." } else { "This folder is empty." }).role(TextRole::Caption).tone(Tone::Muted)).padding([8.0, 8.0]));
        }
        let map = Element::new(Treemap::new(self.u.map.clone(), here.size).on_open(Msg::Enter));
        column().spacing(8.0).padding(14.0).width(Length::Fill).height(Length::Fill).push(header).push(text(note).role(TextRole::Caption).tone(Tone::Muted)).push(row().spacing(14.0).width(Length::Fill).height(Length::Fill).push(container(scrollable(list)).width(370.0).height(Length::Fill)).push(map)).into()
    }

    fn drive_list(&self, mut side: Column<Msg>) -> Column<Msg> {
        side = side.push(section("Drives"));
        match &self.d.drives {
            Some(Ok(list)) => {
                for d in list {
                    let state = if d.mount.is_some() { "mounted" } else { "not mounted" };
                    let label = row()
                        .spacing(9.0)
                        .align(Align::Center)
                        .width(Length::Fill)
                        .push(icon(if d.external { icons::USB } else { icons::HARD_DRIVE }).size(16.0))
                        .push(column().spacing(3.0).width(Length::Fill).push(text(d.title().to_owned()).role(TextRole::Strong).no_wrap()).push(text(summary(d)).role(TextRole::Caption).tone(Tone::Muted).no_wrap()).push(text(state).role(TextRole::Caption).tone(if d.mount.is_some() { Tone::Good } else { Tone::Faint })));
                    side = side.push(Button::new(label).kind(ButtonKind::Ghost).selected(self.d.chosen.as_deref() == Some(d.id.as_str())).width(Length::Fill).align_x(Align::Start).padding([10.0, 9.0]).on_press(Msg::Pick(d.id.clone())));
                }
                if list.is_empty() {
                    side = side.push(container(text("No drives found.").role(TextRole::Caption).tone(Tone::Muted)).padding([10.0, 6.0]));
                }
            }
            Some(Err(_)) => {}
            None => side = side.push(container(text("Looking for drives…").role(TextRole::Caption).tone(Tone::Muted)).padding([10.0, 6.0])),
        }
        side.push(Space::new(0.0, 6.0)).push(nav_item(icons::REFRESH_CW, "Look Again", false, Msg::FindDrives))
    }

    fn drives_view(&self) -> Element<Msg> {
        let message = |glyph, title: &str, more: String| -> Element<Msg> { container(column().spacing(8.0).align(Align::Center).push(icon(glyph).size(42.0).tone(Tone::Faint)).push(text(title.to_owned()).role(TextRole::Title).tone(Tone::Muted)).push(text(more).role(TextRole::Caption).tone(Tone::Faint))).center().width(Length::Fill).height(Length::Fill).into() };
        let d = match (&self.d.drives, self.d.drive()) {
            (Some(Err(why)), _) => {
                return message(icons::TRIANGLE_ALERT, "The drives could not be listed", why.clone());
            }
            (None, _) => return message(icons::HARD_DRIVE, "Looking for drives…", String::new()),
            (_, None) => {
                return message(icons::USB, "Choose a drive", "Plug one in, then Look Again, if it is not on the left.".into());
            }
            (_, Some(d)) => d,
        };
        let idle = self.d.busy.is_none();
        let place = if d.startup {
            "Startup disk"
        } else if d.external {
            "External"
        } else {
            "Built in"
        };
        let header = row().spacing(12.0).align(Align::Center).width(Length::Fill).push(icon(if d.external { icons::USB } else { icons::HARD_DRIVE }).size(34.0).tone(Tone::Accent)).push(column().spacing(3.0).width(Length::Fill).push(text(d.title().to_owned()).role(TextRole::Title).no_wrap()).push(text(format!("{}  ·  {place}", summary(d))).role(TextRole::Caption).tone(Tone::Muted)));
        let fact = |name: &str, value: String| row().spacing(10.0).width(Length::Fill).push(container(text(name.to_owned()).role(TextRole::Caption).tone(Tone::Muted)).width(110.0)).push(text(value).mono().role(TextRole::Caption));
        let mut facts = column().spacing(7.0).width(Length::Fill).push(fact("Identifier", d.id.clone())).push(fact("File system", if d.fs.is_empty() { "None".into() } else { d.fs.clone() })).push(fact("Size", human_size(d.size))).push(fact("Mounted at", d.mount.as_deref().map_or("Not mounted".into(), |m| m.display().to_string())));
        if let Some(disk) = d.mount.as_deref().and_then(|m| self.disks.iter().find(|k| k.mount == m)).filter(|k| k.total > 0) {
            let share = disk.used() as f32 / disk.total as f32;
            facts = facts.push(fact("In use", format!("{} of {}, {} free", human_size(disk.used()), human_size(disk.total), human_size(disk.free)))).push(container(progress_bar(share).height(6.0).tone(if share > 0.9 { Tone::Bad } else { Tone::Accent })).width(420.0));
        }

        let mut actions = row().spacing(8.0).align(Align::Center);
        if d.startup {
            actions = actions.push(text("The disk your computer started from stays mounted.").role(TextRole::Caption).tone(Tone::Muted));
        } else {
            if d.mount.is_some() {
                actions = actions.push(button("Unmount").on_press_maybe(idle.then_some(Msg::Do(Action::Unmount))));
            } else if !d.fs.is_empty() {
                actions = actions.push(button("Mount").kind(ButtonKind::Accent).on_press_maybe(idle.then_some(Msg::Do(Action::Mount))));
            }
            if d.external {
                actions = actions.push(button("Eject").on_press_maybe(idle.then_some(Msg::Do(Action::Eject))));
            }
        }
        if let Some(mount) = d.mount.clone() {
            actions = actions.push(button("See What Is Using It").on_press_maybe(idle.then_some(Msg::Scan(mount))));
        }

        let mut col = column().spacing(16.0).padding(22.0).width(Length::Fill).height(Length::Fill).push(header).push(facts).push(actions);
        if let Some(doing) = &self.d.busy {
            col = col.push(notice(Tone::Accent, doing.clone()));
        }
        match &self.d.outcome {
            Some(Ok(said)) => col = col.push(notice(Tone::Good, said.clone())),
            Some(Err(why)) => col = col.push(notice(Tone::Bad, why.clone())),
            None => {}
        }

        // Formatting, apart from the rest and never one click away.
        let mut erase = column().spacing(10.0).width(Length::Fill).push(text("Format").role(TextRole::Strong));
        if let Some(why) = drives::format_refusal(d) {
            erase = erase.push(row().spacing(6.0).align(Align::Center).push(icon(icons::LOCK).size(14.0).tone(Tone::Muted)).push(text(why).role(TextRole::Caption).tone(Tone::Muted)));
        } else if Fs::available().is_empty() {
            erase = erase.push(text("Formatting is not available on this system yet.").role(TextRole::Caption).tone(Tone::Muted));
        } else if let Some(form) = &self.d.form {
            let kinds = Fs::available();
            let field = |name: String, input: Element<Msg>| row().spacing(10.0).align(Align::Center).push(container(text(name).role(TextRole::Caption).tone(Tone::Muted)).width(110.0)).push(input);
            erase = erase
                .push(notice(Tone::Bad, format!("Everything on {} will be erased. This can't be undone.", d.title())))
                .push(field("File system".into(), segmented(kinds.iter().map(|k| k.name()), kinds.iter().position(|k| *k == form.fs), Msg::FormFs).into()))
                .push(row().spacing(10.0).push(Space::new(110.0, 0.0)).push(container(text(form.fs.note()).role(TextRole::Caption).tone(Tone::Muted)).width(420.0)))
                .push(field("New name".into(), text_input("Untitled", form.name.clone()).on_input(Msg::FormName).width(260.0).into()))
                .push(field(format!("Type {}", d.title()), text_input(d.title().to_owned(), form.confirm.clone()).on_input(Msg::FormConfirm).on_submit(Msg::FormGo).on_cancel(Msg::FormCancel).width(260.0).into()));
            let problem = self.d.form_problem();
            if let Some(why) = problem.as_ref().filter(|_| !form.confirm.is_empty() || form.fs.label(&form.name).is_err()) {
                erase = erase.push(row().spacing(10.0).push(Space::new(110.0, 0.0)).push(text(why.clone()).role(TextRole::Caption).tone(Tone::Warn)));
            }
            erase = erase.push(row().spacing(8.0).push(Space::new(110.0, 0.0)).push(button("Cancel").on_press(Msg::FormCancel)).push(button("Erase and Format").kind(ButtonKind::Accent).on_press_maybe((problem.is_none() && idle).then_some(Msg::FormGo))));
        } else {
            erase = erase.push(text("Erases the drive and gives it a new, empty file system.").role(TextRole::Caption).tone(Tone::Muted)).push(row().push(button("Format…").on_press_maybe(idle.then_some(Msg::AskFormat))));
        }
        scrollable(col.push(Space::new(0.0, 4.0)).push(erase)).into()
    }
}

/// A drive's size, file system and whether it is mounted, in a line.
fn summary(d: &Drive) -> String {
    let fs = if d.fs.is_empty() { "not formatted" } else { &d.fs };
    format!("{} · {fs}", human_size(d.size))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        snapshots(PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| "target/snapshots".into())));
        return;
    }
    // Time a scan without opening a window: `neo-disk --measure ~/Downloads`.
    if let Some(i) = args.iter().position(|a| a == "--measure") {
        let root = PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| ".".into()));
        let (progress, began) = (Progress::default(), Instant::now());
        let mut index = scan::scan(&root, scan::Options::default(), &progress);
        let tree = index.entry();
        println!("{} files in {} folders, {}, in {:.2} s", tree.files, index.folders(), human_size(tree.size), began.elapsed().as_secs_f32());
        // And again, reading only what has changed since.
        let began = Instant::now();
        let report = scan::refresh(&mut index, &Progress::default());
        println!("brought up to date in {:.2} s: {}", began.elapsed().as_secs_f32(), if report.full { "everything read again".into() } else { format!("{} folders read again", report.reread) });
        // And what keeping it between runs costs.
        let dir = std::env::temp_dir().join(format!("neo-disk-measure-{}", std::process::id()));
        let began = Instant::now();
        if store::save(&dir, &index).is_ok() {
            let size = std::fs::metadata(store::file(&dir, &index.root)).map_or(0, |m| m.len());
            let saved = began.elapsed();
            let began = Instant::now();
            let back = store::load(&dir, &index.root);
            println!("saved as {} in {:.2} s, read back in {:.2} s{}", human_size(size), saved.as_secs_f32(), began.elapsed().as_secs_f32(), if back.as_ref() == Some(&index) { "" } else { ", but not as it was saved" });
        }
        let _ = std::fs::remove_dir_all(dir);
        return;
    }
    let mut app = NeoDisk::new();
    if let Some(path) = args.first() {
        let p = PathBuf::from(path);
        if !p.is_dir() {
            eprintln!("neo-disk: {path} is not a folder");
            std::process::exit(2);
        }
        app.usage.target = Some(p.canonicalize().unwrap_or(p));
    }
    if let Err(e) = neo::run_reactive(app) {
        eprintln!("neo-disk: {e}");
        std::process::exit(1);
    }
}

/// A made-up disk to show, so snapshots and tests do not depend on what
/// is on this computer.
fn sample() -> Entry {
    const GB: u64 = 1_000_000_000;
    let file = |name: &str, size: u64| Entry { name: name.into(), size, files: 1, ..Default::default() };
    fn folder(name: &str, children: Vec<Entry>) -> Entry {
        let mut children = children;
        children.sort_by_key(|c| std::cmp::Reverse(c.size));
        Entry { name: name.into(), size: children.iter().map(|c| c.size).sum(), dir: true, files: children.iter().map(|c| c.files).sum(), children, ..Default::default() }
    }
    let small = |n: u64, size: u64| Entry { name: format!("{n} smaller items"), size, files: n, group: true, ..Default::default() };
    folder(
        "home",
        vec![
            folder("Movies", vec![file("Holiday 2025.mov", 38 * GB), file("Wedding.mov", 21 * GB), folder("Clips", vec![file("drone-1.mp4", 6 * GB), file("drone-2.mp4", 5 * GB), file("beach.mp4", 3 * GB), small(48, GB)])]),
            folder("Repositories", vec![folder("neo", vec![folder("target", vec![folder("debug", vec![file("deps", 14 * GB), file("incremental", 6 * GB)]), folder("release", vec![file("deps", 5 * GB)])]), folder("crates", vec![small(310, GB / 4)])]), folder("koka", vec![file("dist-newstyle", 4 * GB), small(2100, GB / 2)])]),
            folder("Pictures", vec![folder("2025", vec![file("raw", 11 * GB), small(3200, 4 * GB)]), folder("2024", vec![small(5400, 9 * GB)])]),
            folder("Library", vec![file("Caches", 9 * GB), file("Mail", 5 * GB), small(41000, 3 * GB)]),
            folder("Downloads", vec![file("ubuntu-26.04.iso", 6 * GB), file("xcode.xip", 8 * GB), small(120, 2 * GB)]),
            file("swapfile", 4 * GB),
            small(900, GB / 5),
        ],
    )
}

/// The app showing the made-up disk.
fn showing_sample() -> NeoDisk {
    let mut app = NeoDisk::new();
    const GB: u64 = 1_000_000_000;
    app.usage.target = Some(PathBuf::from("/Users/sam"));
    app.usage.scan_no = 1;
    app.usage = app.usage.step(&Msg::Scanned(1, Arc::new(sample()), How::Measured));
    app.usage.took = Some(Duration::from_millis(8400));
    app.disks = vec![Disk { name: "Macintosh HD".into(), mount: "/".into(), total: 494 * GB, free: 59 * GB, removable: false }, Disk { name: "Backup".into(), mount: "/Volumes/Backup".into(), total: 2000 * GB, free: 1310 * GB, removable: true }];
    app
}

/// Made-up drives, and a record of every command asked for in place of
/// running any.
fn showing_drives() -> (NeoDisk, Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
    const GB: u64 = 1_000_000_000;
    let mac = cfg!(target_os = "macos");
    let id = |n: &str, linux: &str| if mac { n.to_owned() } else { linux.to_owned() };
    let list = vec![
        Drive { id: id("disk3s1s1", "/dev/nvme0n1p2"), parent: id("disk3", "/dev/nvme0n1"), name: "Macintosh HD".into(), size: 494 * GB, fs: "APFS".into(), mount: Some("/".into()), startup: true, ..Default::default() },
        Drive { id: id("disk6s2", "/dev/sdb1"), parent: id("disk6", "/dev/sdb"), name: "HOLIDAY".into(), size: 64 * GB, fs: "ExFAT".into(), mount: Some("/Volumes/HOLIDAY".into()), external: true, ..Default::default() },
        Drive { id: id("disk7s1", "/dev/sdc1"), parent: id("disk7", "/dev/sdc"), name: "Backup".into(), size: 2000 * GB, fs: "APFS".into(), mount: None, external: true, ..Default::default() },
    ];
    let mut app = showing_sample();
    app.disks.push(Disk { name: "HOLIDAY".into(), mount: "/Volumes/HOLIDAY".into(), total: 64 * GB, free: 23 * GB, removable: true });
    let ran = Arc::new(std::sync::Mutex::new(vec![]));
    let record = ran.clone();
    app.runner = Arc::new(move |steps| {
        record.lock().unwrap().extend(steps.iter().cloned());
        Ok(String::new())
    });
    // As the Drives tab is when it has been opened and the drives found.
    app.tab = Tab::Drives;
    app.drives = app.drives.step(&Msg::Tab(Tab::Drives)).step(&Msg::Found(Ok(list.clone())));
    app.lister = Arc::new(move || Ok(list.clone()));
    (app, ran)
}

fn harness(app: NeoDisk) -> neo::testing::ReactiveHarness<NeoDisk> {
    neo::testing::reactive(app, Size::new(1180.0, 740.0)).expect("GPU")
}

fn snapshots(dir: PathBuf) {
    std::fs::create_dir_all(&dir).expect("create snapshot dir");
    for (name, scheme, into) in [("disk-overview", neo_desktop::SchemePref::Light, None), ("disk-folder", neo_desktop::SchemePref::Dark, Some(1))] {
        let mut app = showing_sample();
        app.desktop.appearance.scheme = scheme;
        if let Some(i) = into {
            app.usage = app.usage.step(&Msg::Enter(i));
        }
        let mut h = harness(app);
        h.move_to(neo::Point::new(820.0, 420.0));
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 1.0).expect("write png");
        println!("wrote {}", path.display());
    }
    for (name, scheme, form) in [("disk-drives", neo_desktop::SchemePref::Light, false), ("disk-format", neo_desktop::SchemePref::Dark, true)] {
        let (mut app, _) = showing_drives();
        app.desktop.appearance.scheme = scheme;
        if form {
            app.drives = app.drives.step(&Msg::AskFormat).step(&Msg::FormName("Trip 2026".into())).step(&Msg::FormConfirm("HOLI".into()));
        }
        let mut h = harness(app);
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 1.0).expect("write png");
        println!("wrote {}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo::Point;

    const GB: u64 = 1_000_000_000;

    /// NeoToolbox's Restart button runs this: since the toolkit's restart
    /// warning (c39638c), as the restart that goes ahead without asking.
    #[test]
    fn neotoolbox_can_ask_neodisk_to_restart() {
        use neo_desktop::control::Invocation;
        assert!(matches!(commands().resolve(&Invocation::new("disk.updates.restart")), Ok(Msg::Desktop(DesktopMsg::RestartNow))));
    }

    #[test]
    fn a_restart_waits_for_a_drive_being_worked_on_or_a_deletion() {
        let (app, _) = showing_drives();
        let idle = app.drives.clone();
        let not_deleting = Deleting::default();
        assert_eq!(restart_hold(&idle, &not_deleting), None, "nothing under way, nothing to wait for");
        // Mounting, unmounting, ejecting and formatting are waited for.
        for action in [Action::Mount, Action::Unmount, Action::Eject] {
            let busy = idle.step(&Msg::Do(action.clone()));
            assert!(busy.busy.is_some(), "{action:?} is under way");
            assert_eq!(restart_hold(&busy, &not_deleting).as_deref(), Some("the disk operation finishes"), "{action:?}");
            // Once it is done, well or not, restarts go ahead.
            assert_eq!(restart_hold(&busy.step(&Msg::Done(Ok(String::new()))), &not_deleting), None);
            assert_eq!(restart_hold(&busy.step(&Msg::Done(Err("no".into()))), &not_deleting), None);
        }
        #[cfg(unix)]
        {
            let formatting = idle.step(&Msg::AskFormat).step(&Msg::FormName("camera".into())).step(&Msg::FormConfirm("HOLIDAY".into())).step(&Msg::FormGo);
            assert!(formatting.busy.as_deref().is_some_and(|b| b.starts_with("Formatting")), "{:?}", formatting.busy);
            assert_eq!(restart_hold(&formatting, &not_deleting).as_deref(), Some("the disk operation finishes"));
        }
        // Something on its way to the Trash is waited for too.
        let deleting = Deleting { busy: true, ..Deleting::default() };
        assert_eq!(restart_hold(&idle, &deleting), Some(format!("the move to the {TRASH} finishes")));
        let deleted = deleting.step(&Msg::Deleted(Ok(String::new())), &app.usage);
        assert_eq!(restart_hold(&idle, &deleted), None);
    }

    #[test]
    fn every_command_is_a_message() {
        use neo_desktop::control::Invocation;
        let commands = commands();
        for info in commands.commands().filter(|i| i.args.is_empty()) {
            assert!(commands.resolve(&Invocation::new(&info.name)).is_ok(), "{} runs", info.name);
        }
        let run = |name: &str, arg: &str| commands.resolve(&Invocation { name: name.into(), args: vec![arg.into()] });
        assert!(matches!(run("disk.measure", "Downloads"), Ok(Msg::Scan(p)) if p.is_absolute() && p.ends_with("Downloads")), "made whole from where NeoDisk is");
        assert!(matches!(run("disk.drive.pick", "disk4s1"), Ok(Msg::Pick(id)) if id == "disk4s1"));
        assert!(commands.resolve(&Invocation::new("disk.measure")).is_err(), "a path is needed");
    }

    #[test]
    fn a_typed_command_refuses_a_bad_argument() {
        use neo_desktop::control::{Effect, Invocation};
        let commands = commands();
        let why = commands.resolve(&Invocation { name: "disk.measure".into(), args: vec!["".into()] }).expect_err("a path can't be empty");
        assert!(why.contains("(path) should be a path"), "{why}");
        let why = commands.resolve(&Invocation { name: "disk.drive.pick".into(), args: vec!["sdb1".into(), "sdc1".into()] }).expect_err("one drive at a time");
        assert!(why.contains("takes at most 1 argument"), "{why}");
        for info in commands.commands() {
            assert!(info.params.is_some() && info.effect.is_some(), "{} has types and says what it does", info.name);
        }
        assert_eq!(commands.info("disk.drives.list").and_then(|i| i.effect), Some(Effect::Read));
        assert_eq!(commands.info("disk.drive.format").and_then(|i| i.effect), Some(Effect::Outward), "what it is for can't be undone");
    }

    #[test]
    fn the_drives_query_looks_for_the_drives_and_answers_with_them() {
        use neo_desktop::control::Invocation;
        let (mut app, _) = showing_drives();
        let list = app.drives.drives.clone().unwrap().unwrap();
        let answer = Arc::new(Mutex::new(Ok(list.clone())));
        let found = answer.clone();
        app.lister = Arc::new(move || found.lock().unwrap().clone());
        let mut h = harness(app);
        let ask = |h: &mut neo::testing::ReactiveHarness<NeoDisk>| {
            let (m, answer) = h.app().handle().shared.control.with(|c| c.commands().resolve_asking(&Invocation::new("disk.drives.list"))).unwrap();
            send(h, m);
            answer.unwrap().wait()
        };
        *answer.lock().unwrap() = Ok(list[1..].to_vec());
        let got = ask(&mut h).unwrap();
        assert_eq!(got.as_array().map(Vec::len), Some(2), "looked for again: {got}");
        assert_eq!((got[0]["name"].clone(), got[0]["external"].clone(), got[0]["mount"].is_string()), (json!("HOLIDAY"), json!(true), true));
        assert_eq!(got[1].get("mount"), None, "Backup is not mounted");
        *answer.lock().unwrap() = Err("no lsblk".into());
        assert_eq!(ask(&mut h).unwrap_err(), "no lsblk");
    }

    #[test]
    fn disks_are_the_ones_a_person_would_name() {
        if cfg!(target_os = "macos") {
            assert!(is_a_disk(Path::new("/")) && is_a_disk(Path::new("/Volumes/Backup")));
            assert!(!is_a_disk(Path::new("/System/Volumes/Data")), "part of the startup disk, mounted again");
            assert!(!is_a_disk(Path::new("/System/Volumes/VM")));
        } else if cfg!(unix) {
            assert!(is_a_disk(Path::new("/")) && is_a_disk(Path::new("/home")) && is_a_disk(Path::new("/mnt/data")));
            assert!(!is_a_disk(Path::new("/boot/efi")) && !is_a_disk(Path::new("/snap/core/1")) && !is_a_disk(Path::new("/run/user/1000")));
            assert!(is_a_disk(Path::new("/bootstrap")), "only /boot itself and what is under it");
        }
        // This computer has at least one, with room accounted for.
        let found = disks();
        assert!(!found.is_empty());
        assert!(found.iter().all(|d| d.total > 0 && d.used() <= d.total));
    }

    type H = neo::testing::ReactiveHarness<NeoDisk>;

    fn usage(h: &H) -> Usage {
        h.app().handle().usage.sample()
    }

    fn drives(h: &H) -> DriveTab {
        h.app().handle().drives.sample()
    }

    /// Lets the threads the app started finish and report back.
    fn settle(h: &mut H) {
        for _ in 0..2000 {
            let (u, d) = (usage(h), drives(h));
            if !u.running && !d.listing && d.busy.is_none() && !h.app().handle().deleting.sample().busy {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
            h.advance(Duration::from_millis(5));
        }
        panic!("the work the app started did not finish");
    }

    /// Sends `m` and waits for what it started.
    fn send(h: &mut H, m: Msg) {
        h.app_mut().send(m);
        settle(h);
    }

    #[test]
    fn going_into_folders_and_back() {
        let mut h = harness(showing_sample());
        let here = |h: &H| usage(h).current().unwrap().name.clone();
        assert_eq!(here(&h), "home");
        assert_eq!(usage(&h).current().unwrap().children[0].name, "Movies", "largest first");
        send(&mut h, Msg::Enter(0));
        assert_eq!((here(&h).as_str(), usage(&h).folder_path().unwrap()), ("Movies", PathBuf::from("/Users/sam/Movies")));
        // A file is not somewhere to go.
        send(&mut h, Msg::Enter(0));
        assert_eq!(here(&h), "Movies");
        send(&mut h, Msg::Enter(2));
        assert_eq!(usage(&h).folder_path().unwrap(), PathBuf::from("/Users/sam/Movies/Clips"));
        assert_eq!(usage(&h).map.len(), 4, "the map follows: three clips and the small things");
        send(&mut h, Msg::Up);
        assert_eq!(here(&h), "Movies");
        send(&mut h, Msg::Enter(2));
        send(&mut h, Msg::Jump(0));
        assert_eq!((here(&h).as_str(), usage(&h).path.len()), ("home", 0));
        send(&mut h, Msg::Up);
        assert_eq!(here(&h), "home", "nowhere above the top");
        // An index that is not there does nothing.
        send(&mut h, Msg::Enter(99));
        assert!(usage(&h).path.is_empty());
    }

    #[test]
    fn deleting_is_asked_first_and_can_be_called_off() {
        let root = std::env::temp_dir().join(format!("neo-disk-delete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("big")).unwrap();
        std::fs::write(root.join("big/data.bin"), vec![1u8; 2_000_000]).unwrap();
        std::fs::write(root.join("note.txt"), vec![1u8; 400_000]).unwrap();
        // A Trash of the test's own: what goes in it is gone, except what is in use.
        let trashed: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let mut app = NeoDisk::new();
        let bin = trashed.clone();
        app.trasher = Arc::new(move |path| {
            if path.ends_with("note.txt") {
                return Err("it is in use".into());
            }
            bin.lock().unwrap().push(path.to_owned());
            std::fs::remove_dir_all(path).map_err(|e| e.to_string())
        });
        let mut h = harness(app);
        let deleting = |h: &neo::testing::ReactiveHarness<NeoDisk>| h.app().handle().deleting.sample();
        send(&mut h, Msg::Scan(root.clone()));
        send(&mut h, Msg::Delete);
        assert!(trashed.lock().unwrap().is_empty() && !deleting(&h).busy, "nothing was asked about");
        send(&mut h, Msg::AskDelete(0));
        let doomed = deleting(&h).asked.expect("asked about");
        assert!(doomed.path == root.join("big") && doomed.name == "big" && doomed.size >= 2_000_000, "{doomed:?}");
        // Called off, by its button or by going elsewhere: nothing happens to it.
        send(&mut h, Msg::KeepIt);
        assert!(deleting(&h).asked.is_none() && root.join("big/data.bin").exists());
        send(&mut h, Msg::AskDelete(0));
        send(&mut h, Msg::Enter(0));
        send(&mut h, Msg::Delete);
        assert!(root.join("big/data.bin").exists() && trashed.lock().unwrap().is_empty());
        send(&mut h, Msg::Up);
        send(&mut h, Msg::AskDelete(99));
        assert!(deleting(&h).asked.is_none(), "nothing there, nothing asked");
        // One that goes wrong says why, and stays in the list.
        send(&mut h, Msg::AskDelete(1));
        send(&mut h, Msg::Delete);
        assert_eq!(deleting(&h).outcome, Some(Err("note.txt was not deleted: it is in use".into())));
        assert_eq!(usage(&h).current().unwrap().children.len(), 2);
        // One that goes well is said to have, and the folder is measured again without it.
        send(&mut h, Msg::AskDelete(0));
        send(&mut h, Msg::Delete);
        assert_eq!(*trashed.lock().unwrap(), [root.join("big")]);
        assert!(deleting(&h).outcome.is_some_and(|o| o.is_ok_and(|said| said.starts_with("Moved big ("))));
        assert_eq!(usage(&h).current().unwrap().children.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["note.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tab_chosen_again_goes_back_to_its_top() {
        let root = std::env::temp_dir().join(format!("neo-disk-top-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("big")).unwrap();
        std::fs::write(root.join("big/data.bin"), vec![1u8; 2_000_000]).unwrap();
        let mut h = harness(NeoDisk::new());
        send(&mut h, Msg::Scan(root.clone()));
        send(&mut h, Msg::Enter(0));
        assert_eq!(usage(&h).path, [0]);
        // From the other tab, back to the folder that was showing.
        send(&mut h, Msg::Tab(Tab::Drives));
        send(&mut h, Msg::Tab(Tab::Usage));
        assert_eq!(usage(&h).path, [0]);
        send(&mut h, Msg::Tab(Tab::Usage));
        assert!(usage(&h).path.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_real_folder_is_measured_and_shown() {
        let root = std::env::temp_dir().join(format!("neo-disk-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("big")).unwrap();
        std::fs::write(root.join("big/data.bin"), vec![1u8; 3_000_000]).unwrap();
        std::fs::write(root.join("note.txt"), vec![1u8; 400_000]).unwrap();
        let mut h = harness(NeoDisk::new());
        h.app_mut().send(Msg::Scan(root.clone()));
        assert!(usage(&h).running, "measuring goes on away from the window");
        settle(&mut h);
        let u = usage(&h);
        let here = u.current().expect("a result");
        assert_eq!(here.files, 2);
        assert!(here.size >= 3_400_000);
        assert_eq!(here.children.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["big", "note.txt"]);
        assert_eq!(h.app().handle().title.sample(), format!("{} · NeoDisk", root.display()));
        // Measuring again stays in the folder showing, and reads little.
        send(&mut h, Msg::Enter(0));
        send(&mut h, Msg::Rescan);
        assert_eq!(usage(&h).current().unwrap().name, "big");
        assert!(matches!(usage(&h).how, How::Updated(_)), "{:?}", usage(&h).how);
        // From scratch reads everything, and starts over from the top.
        send(&mut h, Msg::RescanFully);
        assert!(usage(&h).path.is_empty() && usage(&h).current().is_some());
        assert_eq!(usage(&h).how, How::Measured);
        // A scan that another replaced is ignored when it reports.
        let stale = usage(&h).scan_no - 1;
        send(&mut h, Msg::Scanned(stale, Arc::new(Entry { name: "old".into(), ..Default::default() }), How::Measured));
        assert_ne!(usage(&h).current().unwrap().name, "old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_result_is_saved_and_shown_again_next_time() {
        let root = std::env::temp_dir().join(format!("neo-disk-saved-{}", std::process::id()));
        let cache = std::env::temp_dir().join(format!("neo-disk-saved-cache-{}", std::process::id()));
        for dir in [&root, &cache] {
            let _ = std::fs::remove_dir_all(dir);
        }
        std::fs::create_dir_all(root.join("big")).unwrap();
        std::fs::write(root.join("big/data.bin"), vec![1u8; 3_000_000]).unwrap();
        let mut first = NeoDisk::new();
        assert!(first.usage.cache.is_none(), "tests keep nothing unless they say where");
        first.usage.cache = Some(cache.clone());
        let mut first = harness(first);
        send(&mut first, Msg::Scan(root.clone()));
        assert_eq!(usage(&first).how, How::Measured);
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1, "the index was saved");
        let size = usage(&first).current().unwrap().size;

        // Another run: what was saved is found, and only checked.
        let mut second = NeoDisk::new();
        second.usage.cache = Some(cache.clone());
        let mut second = harness(second);
        let saved = store::load(&cache, &root.canonicalize().unwrap()).expect("an index to start from");
        assert_eq!(saved.entry().size, size);
        send(&mut second, Msg::Scan(root.clone()));
        assert!(matches!(usage(&second).how, How::Updated(_)), "brought up to date, not measured again: {:?}", usage(&second).how);
        assert_eq!(usage(&second).current().unwrap().size, size);
        // A saved result arriving is shown, with the checking still going on.
        let mut checking = usage(&second);
        checking.running = true;
        let checking = checking.step(&Msg::Scanned(checking.scan_no, Arc::new(saved.entry()), How::Saved(7200)));
        assert!(checking.running && checking.current().is_some());
        assert_eq!(ago(7200), "2 hours ago");
        assert_eq!((ago(5), ago(60), ago(200_000)), ("a moment ago".into(), "1 minute ago".into(), "2 days ago".into()));
        // A scan that was stopped is not saved over a whole one.
        let before = std::fs::read(store::file(&cache, &root.canonicalize().unwrap())).unwrap();
        let u = usage(&second);
        u.progress.cancel.store(true, Ordering::Relaxed);
        let job = Job { no: 99, target: root.clone(), index: u.index.clone(), cache: Some(cache.clone()), progress: u.progress.clone(), fully: true };
        job.run(&mut |_| {});
        assert_eq!(std::fs::read(store::file(&cache, &root.canonicalize().unwrap())).unwrap(), before);
        for dir in [&root, &cache] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn stopping_a_scan_keeps_what_was_found_and_says_so() {
        let mut app = showing_sample();
        app.usage.running = true;
        let mut h = harness(app);
        h.app_mut().send(Msg::Cancel);
        assert!(usage(&h).progress.cancel.load(Ordering::Relaxed));
        let no = usage(&h).scan_no;
        send(&mut h, Msg::Scanned(no, Arc::new(sample()), How::Measured));
        let u = usage(&h);
        assert!(u.stopped && !u.running && u.current().is_some());
    }

    #[test]
    fn measuring_is_said_to_have_begun_and_ended() {
        let root = std::env::temp_dir().join(format!("neo-disk-said-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.bin"), vec![1u8; 5000]).unwrap();
        let mut h = harness(NeoDisk::new());
        let (tx, rx) = std::sync::mpsc::channel();
        h.app().handle().shared.control.with(|c| c.watch(tx));
        send(&mut h, Msg::Scan(root.clone()));
        let said: Vec<_> = rx.try_iter().collect();
        assert!(said.iter().any(|e| e.contains("measure-started")), "{said:?}");
        assert!(said.iter().any(|e| e.contains("\"measured\"") && e.contains("\"files\":1")), "{said:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_tab_is_a_held_choice_and_measuring_goes_back_to_usage() {
        let (app, _) = showing_drives();
        let mut h = harness(app);
        let tab = h.app().handle().tab.clone();
        assert_eq!(tab.sample(), Tab::Drives);
        assert_eq!(h.app().handle().title.sample(), "Drives · NeoDisk");
        send(&mut h, Msg::Tab(Tab::Usage));
        assert_eq!(tab.sample(), Tab::Usage);
        assert_eq!(h.app().handle().title.sample(), "/Users/sam · NeoDisk");
        send(&mut h, Msg::Tab(Tab::Drives));
        // Choosing the tab leaves what was measured alone.
        assert_eq!(usage(&h).current().unwrap().name, "home");
        let root = std::env::temp_dir().join(format!("neo-disk-tab-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        send(&mut h, Msg::Scan(root.clone()));
        assert_eq!(tab.sample(), Tab::Usage);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_list_and_the_map_both_open_folders() {
        let mut h = harness(showing_sample());
        h.render(1.0);
        // The first row of the list: Movies.
        h.click(Point::new(360.0, 152.0));
        assert_eq!(usage(&h).current().unwrap().name, "Movies");
        send(&mut h, Msg::Jump(0));
        h.render(1.0);
        // The top-left block of the map is the largest thing: Movies again.
        h.click(Point::new(660.0, 200.0));
        assert_eq!(usage(&h).current().unwrap().name, "Movies");
        // Pointing at a block names it under the map.
        send(&mut h, Msg::Jump(0));
        let before = h.render(1.0);
        h.move_to(Point::new(900.0, 400.0));
        assert!(h.render(1.0) != before);
    }

    fn stick() -> &'static str {
        if cfg!(target_os = "macos") { "disk6s2" } else { "/dev/sdb1" }
    }

    #[test]
    fn the_drives_tab_lists_drives_and_shows_the_one_plugged_in() {
        let app = NeoDisk::new();
        assert_eq!(app.tab, Tab::Usage);
        assert!(app.drives.drives.is_none(), "drives are not looked for until the tab is opened");
        let (mut app, ran) = showing_drives();
        let list = app.drives.drives.clone().unwrap().unwrap();
        // What looking for drives finds, changed as the test goes.
        let answer = Arc::new(Mutex::new(Ok(list.clone())));
        let found = answer.clone();
        app.lister = Arc::new(move || found.lock().unwrap().clone());
        let mut h = harness(app);
        assert_eq!(h.app().handle().tab.sample(), Tab::Drives);
        assert_eq!(drives(&h).drive().unwrap().name, "HOLIDAY", "the first external drive, not the startup disk");
        send(&mut h, Msg::Pick(list[2].id.clone()));
        assert_eq!(drives(&h).drive().unwrap().name, "Backup");
        // A drive that has gone is not left showing.
        *answer.lock().unwrap() = Ok(vec![list[0].clone()]);
        send(&mut h, Msg::FindDrives);
        assert!(drives(&h).drive().unwrap().startup);
        // Looking failed: say so, and nothing is chosen.
        *answer.lock().unwrap() = Err("no lsblk".into());
        send(&mut h, Msg::FindDrives);
        assert!(drives(&h).drive().is_none() && drives(&h).drives == Some(Err("no lsblk".into())));
        // Measuring a drive goes back to the usage tab.
        let root = std::env::temp_dir().join(format!("neo-disk-drive-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        send(&mut h, Msg::Scan(root.clone()));
        assert_eq!(h.app().handle().tab.sample(), Tab::Usage);
        assert!(ran.lock().unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mounting_unmounting_and_ejecting_run_the_systems_commands() {
        let (app, ran) = showing_drives();
        let list = app.drives.drives.clone().unwrap().unwrap();
        let mut h = harness(app);
        send(&mut h, Msg::Do(Action::Unmount));
        assert_eq!(ran.lock().unwrap().last().unwrap()[..2], if cfg!(target_os = "macos") { ["diskutil", "unmount"] } else { ["udisksctl", "unmount"] });
        assert_eq!(drives(&h).outcome, Some(Ok("HOLIDAY is unmounted.".into())));
        assert!(drives(&h).busy.is_none());
        send(&mut h, Msg::Do(Action::Eject));
        assert_eq!(drives(&h).outcome, Some(Ok("HOLIDAY can be unplugged now.".into())));
        // A failure is reported as what the command said.
        let (mut failing, _) = showing_drives();
        failing.runner = Arc::new(|_| Err("the volume is in use".into()));
        let mut failing = harness(failing);
        send(&mut failing, Msg::Do(Action::Unmount));
        assert_eq!(drives(&failing).outcome, Some(Err("Could not unmount HOLIDAY: the volume is in use".into())));
        // The startup disk is left alone whatever is asked.
        let before = ran.lock().unwrap().len();
        send(&mut h, Msg::Pick(list[0].id.clone()));
        send(&mut h, Msg::AskFormat);
        assert!(drives(&h).form.is_none(), "no form for the startup disk");
        send(&mut h, Msg::FormGo);
        send(&mut h, Msg::Do(Action::Format { fs: Fs::ExFat, name: "x".into() }));
        assert_eq!(ran.lock().unwrap().len(), before);
    }

    #[cfg(unix)]
    #[test]
    fn formatting_needs_the_drives_name_typed_out() {
        let (app, ran) = showing_drives();
        let list = app.drives.drives.clone().unwrap().unwrap();
        let mut h = harness(app);
        // Never straight from a message, only through the form.
        send(&mut h, Msg::Do(Action::Format { fs: Fs::ExFat, name: "x".into() }));
        send(&mut h, Msg::FormGo);
        assert!(ran.lock().unwrap().is_empty());
        send(&mut h, Msg::AskFormat);
        assert_eq!(drives(&h).form.as_ref().unwrap().name, "HOLIDAY", "it starts with the name it has");
        send(&mut h, Msg::FormName("Trip 2026".into()));
        for typed in ["", "holiday", "HOLIDA", "Backup"] {
            send(&mut h, Msg::FormConfirm(typed.into()));
            send(&mut h, Msg::FormGo);
            assert!(ran.lock().unwrap().is_empty(), "{typed:?} is not the drive's name");
            assert!(drives(&h).form.is_some());
        }
        // The right name, but a new name the file system can't take.
        send(&mut h, Msg::FormConfirm("HOLIDAY".into()));
        send(&mut h, Msg::FormName("a/b".into()));
        assert!(drives(&h).form_problem().is_some());
        send(&mut h, Msg::FormGo);
        assert!(ran.lock().unwrap().is_empty());
        // Choosing another drive throws the form away, typed name and all.
        send(&mut h, Msg::Pick(list[2].id.clone()));
        assert!(drives(&h).form.is_none());
        send(&mut h, Msg::Pick(stick().into()));
        send(&mut h, Msg::FormGo);
        assert!(ran.lock().unwrap().is_empty());
        // Filled in properly, it goes ahead, on the drive showing.
        send(&mut h, Msg::AskFormat);
        send(&mut h, Msg::FormFs(1));
        send(&mut h, Msg::FormName("camera".into()));
        send(&mut h, Msg::FormConfirm("HOLIDAY".into()));
        assert_eq!(drives(&h).form_problem(), None);
        send(&mut h, Msg::FormGo);
        let ran = ran.lock().unwrap();
        let last = ran.last().unwrap();
        assert_eq!(last.last().unwrap(), stick());
        assert!(last.contains(&"CAMERA".to_owned()), "{last:?}");
        assert!(drives(&h).form.is_none());
        assert_eq!(drives(&h).outcome, Some(Ok("HOLIDAY was erased. It is now CAMERA, formatted as FAT32.".into())));
    }

    #[test]
    fn the_drives_tab_is_reached_and_worked_by_clicking() {
        let (mut app, ran) = showing_drives();
        app.tab = Tab::Usage;
        let mut h = harness(app);
        let usage = h.render(1.0);
        // The right half of the switch at the top of the sidebar.
        h.click(Point::new(190.0, 66.0));
        assert_eq!(h.app().handle().tab.sample(), Tab::Drives);
        assert!(h.render(1.0) != usage);
        // The form shows once asked for, and changes the picture.
        let plain = h.render(1.0);
        send(&mut h, Msg::AskFormat);
        // (Windows formats its own drives: nothing is asked there.)
        assert_eq!(h.render(1.0) != plain, !cfg!(windows));
        assert!(ran.lock().unwrap().is_empty(), "looking and asking run nothing");
    }

    #[test]
    fn the_sidebar_starts_a_scan_of_a_disk_and_menus_follow_the_state() {
        let entry = |h: &H, menu: usize, label: &str| h.app().handle().menus.sample()[menu].entries.iter().find(|e| e.label == label).unwrap().message.is_some();
        let h = harness(NeoDisk::new());
        assert!(!entry(&h, 0, "Measure Again") && !entry(&h, 0, "Show in Files") && !entry(&h, 2, "Up"));
        let mut h = harness(showing_sample());
        assert!(entry(&h, 0, "Measure Again") && entry(&h, 0, "Show in Files"));
        assert!(!entry(&h, 2, "Up"), "already at the top");
        send(&mut h, Msg::Enter(0));
        assert!(entry(&h, 2, "Up"));
        let used = h.app().handle().disks.sample()[0].used();
        assert_eq!(used, 435 * GB);
    }
}
