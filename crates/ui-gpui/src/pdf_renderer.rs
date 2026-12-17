//! The PDF helper processes (`gantry render-pdf`) seen from the GUI: one per PDF file version on screen.
//!
//! [`PdfRenderers`] keeps, per file key, the pure queue ([`Jobs`]), the file's bytes and the live helper. Each helper
//! has a writer thread (requests to its stdin) and a reader thread (replies from its stdout, a `Page` turned into a
//! GPUI [`RenderImage`] there, off the foreground). The reader sends a [`HelperMsg`] on the channel from
//! [`PdfRenderers::events`]; the caller passes each one to [`PdfRenderers::handle`], and calls
//! [`PdfRenderers::tick`] on a timer for the watchdog and the idle end. Every message carries the generation of the
//! process that sent it: a message of a process that was killed or replaced is ignored, which is how a killed
//! helper's late exit never reaches [`Jobs::on_exit`].

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

use app_core::pdf_jobs::{Action, GiveUp, IDLE_END, Jobs, PageCache, PageKey};
use gpui::RenderImage;
use image::{Frame, ImageBuffer, Rgba};
use preview_doc::pdf::{Bitmap, MAX_PAGE_PIXELS};
use preview_doc::pdf_wire::{LoadFailure, Reply, Request, read_reply, write_request};
use protocol::host::HostId;

/// The key of one version of one file: its host, path and modification time, hashed.
pub(crate) fn file_key(host: &HostId, path: &Path, mtime_ms: u64) -> u64 {
    let mut hasher = DefaultHasher::new();
    (host, path, mtime_ms).hash(&mut hasher);
    hasher.finish()
}

/// How to start a helper.
#[derive(Clone, Debug)]
pub(crate) struct HelperCommand {
    /// The program.
    pub(crate) program: PathBuf,
    /// Its arguments.
    pub(crate) args: Vec<String>,
}

impl HelperCommand {
    /// The running Gantry binary with `render-pdf`: on Linux `/proc/self/exe`, so an update installed while Gantry
    /// runs does not change the helper; elsewhere `current_exe`.
    pub(crate) fn current() -> HelperCommand {
        #[cfg(target_os = "linux")]
        let program = PathBuf::from("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("gantry"));
        HelperCommand { program, args: vec!["render-pdf".into()] }
    }

    /// Start a helper for `key` as process `generation`: stdin and stdout piped, stderr discarded, a writer and a
    /// reader thread. The reader sends every reply, then [`Incoming::Exited`], on `events`.
    pub(crate) fn spawn(
        &self,
        key: u64,
        generation: u64,
        events: async_channel::Sender<HelperMsg>,
    ) -> io::Result<ChildIo> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("helper has no pipes"));
        };
        let (requests, queue) = mpsc::channel::<Request>();
        let mut io = ChildIo { child, requests: Some(requests) };
        let writer = thread::Builder::new().name("pdf-helper-writer".into()).spawn(move || {
            let mut out = BufWriter::new(stdin);
            for request in queue {
                if write_request(&mut out, &request).and_then(|()| out.flush()).is_err() {
                    break;
                }
            }
        });
        let reader = writer.and_then(|_| {
            thread::Builder::new().name("pdf-helper-reader".into()).spawn(move || {
                let mut input = BufReader::new(stdout);
                while let Ok(Some(reply)) = read_reply(&mut input) {
                    let msg = HelperMsg { key, generation, incoming: incoming(reply) };
                    if events.send_blocking(msg).is_err() {
                        return;
                    }
                }
                let _ = events.send_blocking(HelperMsg { key, generation, incoming: Incoming::Exited });
            })
        });
        if let Err(err) = reader {
            io.kill();
            return Err(err);
        }
        Ok(io)
    }
}

/// The process side of one helper, behind a trait so tests run without processes.
pub(crate) trait HelperIo {
    /// Queue a request for the helper.
    ///
    /// # Errors
    ///
    /// The helper's input is closed.
    fn send(&mut self, request: &Request) -> io::Result<()>;
    /// Kill the helper and reap it.
    fn kill(&mut self);
}

/// A real helper process.
pub(crate) struct ChildIo {
    child: Child,
    requests: Option<mpsc::Sender<Request>>,
}

// Linux only: its one user, `kill_reaps_a_real_child`, checks /proc.
#[cfg(all(test, target_os = "linux"))]
impl ChildIo {
    /// The process id.
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl HelperIo for ChildIo {
    fn send(&mut self, request: &Request) -> io::Result<()> {
        let requests = self.requests.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        requests.send(request.clone()).map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    fn kill(&mut self) {
        // Closing the queue ends the writer thread; the reader ends at the pipe's end.
        self.requests = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildIo {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A reply as the reader thread hands it over.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// The helper's build.
    Hello {
        /// Its version.
        version: String,
        /// Its commit.
        commit: String,
    },
    /// The file opened; every page's size in points.
    Loaded(Vec<(f32, f32)>),
    /// The file did not open.
    LoadFailed(LoadFailure),
    /// A rendered page, already a GPUI image.
    Page {
        /// The request id.
        id: u64,
        /// The image (BGRA).
        image: Arc<RenderImage>,
        /// Its size for the cache: width * height * 4.
        bytes: u64,
    },
    /// A page could not be rendered.
    PageFailed {
        /// The request id.
        id: u64,
    },
    /// The helper's output ended (it exited, or its output broke).
    Exited,
}

/// One message from a helper's reader thread.
#[derive(Debug)]
pub(crate) struct HelperMsg {
    /// The file key.
    pub(crate) key: u64,
    /// The process generation that sent it.
    pub(crate) generation: u64,
    /// What arrived.
    pub(crate) incoming: Incoming,
}

/// Turn a reply into what the foreground gets (a page becomes a BGRA [`RenderImage`]).
fn incoming(reply: Reply) -> Incoming {
    match reply {
        Reply::Hello { version, commit } => Incoming::Hello { version, commit },
        Reply::Loaded(sizes) => Incoming::Loaded(sizes),
        Reply::LoadFailed(failure) => Incoming::LoadFailed(failure),
        Reply::Page { id, bitmap } => match to_image(bitmap) {
            Some((image, bytes)) => Incoming::Page { id, image, bytes },
            None => Incoming::PageFailed { id },
        },
        Reply::PageFailed { id, .. } => Incoming::PageFailed { id },
    }
}

/// A page bitmap as a GPUI image (GPUI wants BGRA) and its size in bytes; `None` when the size does not match.
fn to_image(bitmap: Bitmap) -> Option<(Arc<RenderImage>, u64)> {
    let Bitmap { width, height, mut rgba } = bitmap;
    // Pages are opaque, so swapping red and blue is the whole conversion.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let buffer = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, rgba)?;
    let bytes = u64::from(width) * u64::from(height) * 4;
    Some((Arc::new(RenderImage::new(vec![Frame::new(buffer)])), bytes))
}

/// What the view needs to hear about.
#[derive(Debug)]
pub(crate) enum RendererEvent {
    /// The file opened; its page sizes in points.
    Loaded(u64, Vec<(f32, f32)>),
    /// The file will not be shown (a helper that crashed on every try is `Broken` with a reason).
    LoadFailed(u64, LoadFailure),
    /// A page arrived: (file, page, width in pixels, image).
    Page(u64, usize, u32, Arc<RenderImage>),
    /// A page could not be rendered at that width.
    PageFailed(u64, usize, u32),
    /// The helper is another build: Gantry has to restart to view PDFs.
    WrongBuild(u64),
}

/// Starts a helper: (file key, generation, events sender).
pub(crate) type Spawner = Box<dyn FnMut(u64, u64, async_channel::Sender<HelperMsg>) -> io::Result<Box<dyn HelperIo>>>;

/// The reason shown when a helper died on every try to open a file.
const CRASHED: &str = "The PDF renderer stopped while opening this file.";
/// The reason shown when the helper could not be started at all.
const NOT_STARTED: &str = "Couldn't start the PDF renderer.";

/// Where a file stands, for a view that is built again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileStatus {
    /// Starting or loading.
    Loading,
    /// Loaded: [`PdfRenderers::sizes`] has the page sizes.
    Ready,
    /// The file will not be shown.
    Failed(LoadFailure),
    /// The helper is another build: Gantry has to restart.
    WrongBuild,
}

/// One file version and its helper.
struct File {
    jobs: Jobs,
    bytes: Arc<[u8]>,
    /// The live helper and its generation.
    live: Option<(u64, Box<dyn HelperIo>)>,
    last_shown: Instant,
    /// The tick round of the last `show`.
    shown_round: u64,
    /// The wanted pages as the view asked, the first `visible` of them on screen.
    wanted: Vec<usize>,
    visible: usize,
    width_px: u32,
    /// The pages the queue was given: `wanted` with the look-ahead cut to what the cache holds.
    planned: Vec<usize>,
    sizes: Option<Vec<(f32, f32)>>,
    /// The render request in flight: (id, page, width).
    in_flight: Option<(u64, usize, u32)>,
    /// The last start failed (so giving up says the helper never started).
    spawn_failed: bool,
    /// `Failed` or `WrongBuild` once the file is given up: nothing more is started or reported.
    ended: Option<FileStatus>,
}

impl File {
    fn kill(&mut self) {
        if let Some((_, mut io)) = self.live.take() {
            io.kill();
        }
    }

    /// Queue a request; a helper whose input is closed is reported by its reader as an exit.
    fn send(&mut self, request: &Request) {
        if let Some((_, io)) = &mut self.live {
            let _ = io.send(request);
        }
    }
}

/// After the helper of `key` was lost (killed or exited): report the page it was rendering and a file given up.
fn report_loss(key: u64, file: &mut File, events: &mut Vec<RendererEvent>) {
    if let Some((_, page, width_px)) = file.in_flight.take()
        && file.jobs.failed(page, width_px)
    {
        events.push(RendererEvent::PageFailed(key, page, width_px));
    }
    if file.jobs.gave_up() == Some(&GiveUp::Crashed) && file.ended.is_none() {
        let reason = if file.spawn_failed { NOT_STARTED } else { CRASHED };
        let failure = LoadFailure::Broken(reason.into());
        file.ended = Some(FileStatus::Failed(failure.clone()));
        file.planned.clear();
        file.kill();
        events.push(RendererEvent::LoadFailed(key, failure));
    }
}

/// Whether `file` holds cache room: not ended, and shown since the tick before last (`round` is the tick count).
fn holds(file: &File, round: u64) -> bool {
    file.ended.is_none() && file.shown_round + 1 >= round
}

/// The bytes a page bitmap will take at `width_px`, from its size in points (0 while the sizes are unknown).
fn estimate(sizes: Option<&[(f32, f32)]>, page: usize, width_px: u32) -> u64 {
    let Some(&(width_pt, height_pt)) = sizes.and_then(|sizes| sizes.get(page)) else { return 0 };
    if width_px == 0 {
        return 0;
    }
    let width = f64::from(width_px);
    let aspect = f64::from(height_pt) / f64::from(width_pt);
    let height = if aspect.is_finite() && aspect > 0.0 { width * aspect } else { f64::INFINITY };
    // The helper scales a page down to the pixel cap; `min` also turns a NaN into the cap.
    let pixels = (width * height).min(MAX_PAGE_PIXELS as f64);
    pixels as u64 * 4
}

/// Every PDF helper of the window, the page cache and the rendered images.
pub(crate) struct PdfRenderers {
    spawner: Spawner,
    files: HashMap<u64, File>,
    cache: PageCache,
    images: HashMap<PageKey, Arc<RenderImage>>,
    tx: async_channel::Sender<HelperMsg>,
    rx: async_channel::Receiver<HelperMsg>,
    next_generation: u64,
    /// Counts the calls of [`PdfRenderers::tick`].
    round: u64,
}

impl PdfRenderers {
    /// Renderers that start `command` as the helper.
    pub(crate) fn new(command: HelperCommand) -> PdfRenderers {
        PdfRenderers::with_spawner(Box::new(move |key, generation, events| {
            Ok(Box::new(command.spawn(key, generation, events)?) as Box<dyn HelperIo>)
        }))
    }

    /// Renderers with their own way to start a helper (tests).
    pub(crate) fn with_spawner(spawner: Spawner) -> PdfRenderers {
        let (tx, rx) = async_channel::unbounded();
        PdfRenderers {
            spawner,
            files: HashMap::new(),
            cache: PageCache::new(),
            images: HashMap::new(),
            tx,
            rx,
            next_generation: 1,
            round: 0,
        }
    }

    /// The channel the helpers' messages arrive on; pass each to [`PdfRenderers::handle`].
    pub(crate) fn events(&self) -> async_channel::Receiver<HelperMsg> {
        self.rx.clone()
    }

    /// Whether any file has a helper or state (the timer for [`PdfRenderers::tick`] runs only then).
    pub(crate) fn active(&self) -> bool {
        !self.files.is_empty()
    }

    /// The file `key` is on screen at `now`: its bytes, the wanted pages in order (the first `visible` of them on
    /// screen) and the render width. Starts nothing: call [`PdfRenderers::tick`] after it. Call it for every PDF on
    /// screen between two ticks: a file not shown since the tick before last stops holding cache room.
    pub(crate) fn show(
        &mut self,
        key: u64,
        bytes: Arc<[u8]>,
        wanted: Vec<usize>,
        visible: usize,
        width_px: u32,
        now: Instant,
    ) {
        let file = self.files.entry(key).or_insert_with(|| File {
            jobs: Jobs::new(now),
            bytes,
            live: None,
            last_shown: now,
            shown_round: 0,
            wanted: Vec::new(),
            visible: 0,
            width_px: 0,
            planned: Vec::new(),
            sizes: None,
            in_flight: None,
            spawn_failed: false,
            ended: None,
        });
        file.last_shown = now;
        file.shown_round = self.round;
        file.visible = visible.min(wanted.len());
        file.wanted = wanted;
        file.width_px = width_px;
        for &page in &file.wanted[..file.visible] {
            self.cache.touch(&(key, page, width_px));
        }
        self.plan(key);
    }

    /// Run the watchdog, end helpers off screen for [`IDLE_END`] and issue what each queue asks for.
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<RendererEvent> {
        self.round += 1;
        // Files that left the screen give up their planned pages (and stop asking for them).
        self.plan_all();
        let idle: Vec<u64> = self
            .files
            .iter()
            .filter(|(_, file)| now.duration_since(file.last_shown) >= IDLE_END && !file.jobs.busy())
            .map(|(key, _)| *key)
            .collect();
        for key in idle {
            self.end(key);
        }
        let mut events = Vec::new();
        let keys: Vec<u64> = self.files.keys().copied().collect();
        for key in keys {
            self.pump(key, now, &mut events);
        }
        events
    }

    /// Apply one message from a helper, then issue what its queue asks for next.
    pub(crate) fn handle(&mut self, msg: HelperMsg, now: Instant) -> Vec<RendererEvent> {
        let mut events = Vec::new();
        let HelperMsg { key, generation, incoming } = msg;
        let Some(file) = self.files.get_mut(&key) else { return events };
        if file.live.as_ref().map(|(live, _)| *live) != Some(generation) {
            // A killed or replaced helper, or a file already ended.
            return events;
        }
        match incoming {
            Incoming::Hello { version, commit } => {
                if version == protocol::build::VERSION && commit == protocol::build::COMMIT {
                    file.jobs.on_hello_ok();
                } else {
                    file.kill();
                    file.ended = Some(FileStatus::WrongBuild);
                    file.planned.clear();
                    events.push(RendererEvent::WrongBuild(key));
                }
            }
            Incoming::Loaded(sizes) => {
                file.jobs.on_loaded(sizes.len());
                file.sizes = Some(sizes.clone());
                events.push(RendererEvent::Loaded(key, sizes));
                self.plan(key);
            }
            Incoming::LoadFailed(failure) => {
                file.jobs.on_load_failed(match &failure {
                    LoadFailure::Encrypted => GiveUp::Encrypted,
                    LoadFailure::Broken(why) => GiveUp::Broken(why.clone()),
                });
                file.kill();
                file.ended = Some(FileStatus::Failed(failure.clone()));
                file.planned.clear();
                events.push(RendererEvent::LoadFailed(key, failure));
            }
            Incoming::Page { id, image, bytes } => {
                if let Some((page, width_px)) = file.jobs.on_page(id) {
                    file.in_flight = None;
                    let page_key = (key, page, width_px);
                    self.cache.insert(page_key, bytes);
                    self.images.insert(page_key, image.clone());
                    // Plan again with the real size, then evict only what no plan holds, so an evicted page is
                    // never asked for again in this pass (two files cannot take each other's pages in turn).
                    self.plan_all();
                    let protected = self.protected();
                    for dropped in self.cache.evict(&protected) {
                        self.images.remove(&dropped);
                    }
                    events.push(RendererEvent::Page(key, page, width_px, image));
                }
            }
            Incoming::PageFailed { id } => {
                file.jobs.on_page_failed(id);
                if let Some((flight, page, width_px)) = file.in_flight
                    && flight == id
                {
                    file.in_flight = None;
                    events.push(RendererEvent::PageFailed(key, page, width_px));
                }
            }
            Incoming::Exited => {
                // Reap it; Jobs counts the exit.
                file.kill();
                file.jobs.on_exit(now);
                report_loss(key, file, &mut events);
            }
        }
        self.pump(key, now, &mut events);
        events
    }

    /// Issue what the queue of `key` asks for until it waits.
    fn pump(&mut self, key: u64, now: Instant, events: &mut Vec<RendererEvent>) {
        let Some(file) = self.files.get_mut(&key) else { return };
        if file.ended.is_some() {
            return;
        }
        let cache = &self.cache;
        while let Some(action) = file.jobs.next_action(now, |page, width_px| cache.contains(&(key, page, width_px))) {
            match action {
                Action::Spawn => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    match (self.spawner)(key, generation, self.tx.clone()) {
                        Ok(io) => {
                            file.live = Some((generation, io));
                            file.spawn_failed = false;
                        }
                        Err(err) => {
                            tracing::warn!("could not start the PDF helper: {err}");
                            file.spawn_failed = true;
                            file.jobs.on_exit(now);
                            report_loss(key, file, events);
                        }
                    }
                }
                Action::SendLoad => {
                    let request = Request::Load(file.bytes.clone());
                    file.send(&request);
                }
                Action::SendRender { id, page, width_px } => {
                    file.in_flight = Some((id, page, width_px));
                    file.send(&Request::Render { id, page: u32::try_from(page).unwrap_or(u32::MAX), width_px });
                }
                Action::Kill { .. } => {
                    file.kill();
                    report_loss(key, file, events);
                }
            }
        }
    }

    /// Give the queue of `key` its wanted pages, the look-ahead cut from the far end when the cache cannot hold it
    /// beside every other on-screen file's planned pages and the old-width images kept for visible pages. A file off
    /// screen or ended plans nothing.
    fn plan(&mut self, key: u64) {
        let round = self.round;
        let Some(file) = self.files.get_mut(&key) else { return };
        if !holds(file, round) {
            file.planned.clear();
            file.jobs.set_wanted(Vec::new(), file.width_px);
            return;
        }
        let mut keys = self.stale_visible();
        // Other files' planned pages are held: the cached ones by `fits`, the rest by their estimate.
        let mut extra = 0;
        for (&other, file) in self.files.iter().filter(|(other, file)| **other != key && holds(file, round)) {
            for &page in &file.planned {
                let page_key = (other, page, file.width_px);
                if !self.cache.contains(&page_key) {
                    extra += estimate(file.sizes.as_deref(), page, file.width_px);
                }
                keys.push(page_key);
            }
        }
        let Some(file) = self.files.get_mut(&key) else { return };
        let width_px = file.width_px;
        let mut pages = Vec::new();
        for (index, &page) in file.wanted.iter().enumerate() {
            let page_key = (key, page, width_px);
            let add = if self.cache.contains(&page_key) { 0 } else { estimate(file.sizes.as_deref(), page, width_px) };
            if !keys.contains(&page_key) {
                keys.push(page_key);
            }
            if index >= file.visible && !self.cache.fits(extra + add, &keys) {
                break;
            }
            extra += add;
            pages.push(page);
        }
        file.planned = pages.clone();
        file.jobs.set_wanted(pages, width_px);
    }

    /// Plan every file again, in a fixed order.
    fn plan_all(&mut self) {
        let mut keys: Vec<u64> = self.files.keys().copied().collect();
        keys.sort_unstable();
        for key in keys {
            self.plan(key);
        }
    }

    /// The images at another width of visible pages whose current width has not arrived yet: kept so a resize or
    /// zoom never shows a blank page.
    fn stale_visible(&self) -> Vec<PageKey> {
        let mut keys = Vec::new();
        for (&key, file) in self.files.iter().filter(|(_, file)| holds(file, self.round)) {
            for &page in &file.wanted[..file.visible] {
                if !self.images.contains_key(&(key, page, file.width_px)) {
                    keys.extend(self.images.keys().filter(|k| k.0 == key && k.1 == page).copied());
                }
            }
        }
        keys
    }

    /// What eviction may not drop: every file's planned pages and the old-width images of visible pages.
    fn protected(&self) -> Vec<PageKey> {
        let mut keys = self.stale_visible();
        for (&key, file) in self.files.iter().filter(|(_, file)| holds(file, self.round)) {
            keys.extend(file.planned.iter().map(|&page| (key, page, file.width_px)));
        }
        keys
    }

    /// The page sizes of a loaded file.
    pub(crate) fn sizes(&self, key: u64) -> Option<&[(f32, f32)]> {
        self.files.get(&key)?.sizes.as_deref()
    }

    /// Where the file stands; `None` when it is not held (never shown, or ended after being off screen).
    pub(crate) fn status(&self, key: u64) -> Option<FileStatus> {
        let file = self.files.get(&key)?;
        Some(match (&file.ended, &file.sizes) {
            (Some(ended), _) => ended.clone(),
            (None, Some(_)) => FileStatus::Ready,
            (None, None) => FileStatus::Loading,
        })
    }

    /// End the helper of `key` and drop its queue, bytes and bitmaps.
    fn end(&mut self, key: u64) {
        if let Some(mut file) = self.files.remove(&key) {
            file.kill();
        }
        self.cache.remove_file(key);
        self.images.retain(|page_key, _| page_key.0 != key);
    }

    /// The image of `page` at exactly `width_px`.
    pub(crate) fn page_image(&self, key: u64, page: usize, width_px: u32) -> Option<Arc<RenderImage>> {
        self.images.get(&(key, page, width_px)).cloned()
    }

    /// The image of `page` at the width closest to `width_px` (drawn stretched until the right one arrives).
    pub(crate) fn any_image(&self, key: u64, page: usize, width_px: u32) -> Option<Arc<RenderImage>> {
        self.images
            .iter()
            .filter(|((k, p, _), _)| *k == key && *p == page)
            .min_by_key(|((_, _, w), _)| w.abs_diff(width_px))
            .map(|(_, image)| image.clone())
    }

    /// Whether `page` failed at `width_px`.
    pub(crate) fn page_failed(&self, key: u64, page: usize, width_px: u32) -> bool {
        self.files.get(&key).is_some_and(|file| file.jobs.failed(page, width_px))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use app_core::pdf_jobs::CACHE_BYTES;

    use super::*;

    const KEY: u64 = 7;
    const W: u32 = 800;

    #[derive(Default)]
    struct Log {
        spawned: Vec<u64>,
        /// Generation -> file key.
        files: HashMap<u64, u64>,
        sent: Vec<(u64, Request)>,
        killed: Vec<u64>,
    }

    struct FakeIo {
        generation: u64,
        log: Rc<RefCell<Log>>,
    }

    impl HelperIo for FakeIo {
        fn send(&mut self, request: &Request) -> io::Result<()> {
            self.log.borrow_mut().sent.push((self.generation, request.clone()));
            Ok(())
        }

        fn kill(&mut self) {
            self.log.borrow_mut().killed.push(self.generation);
        }
    }

    fn setup() -> (PdfRenderers, Rc<RefCell<Log>>) {
        let log = Rc::new(RefCell::new(Log::default()));
        let spawn_log = log.clone();
        let renderers = PdfRenderers::with_spawner(Box::new(move |key, generation, _| {
            spawn_log.borrow_mut().spawned.push(generation);
            spawn_log.borrow_mut().files.insert(generation, key);
            Ok(Box::new(FakeIo { generation, log: spawn_log.clone() }) as Box<dyn HelperIo>)
        }));
        (renderers, log)
    }

    fn msg(generation: u64, incoming: Incoming) -> HelperMsg {
        HelperMsg { key: KEY, generation, incoming }
    }

    fn hello() -> Incoming {
        Incoming::Hello { version: protocol::build::VERSION.into(), commit: protocol::build::COMMIT.into() }
    }

    fn page(id: u64, bytes: u64) -> Incoming {
        let (image, _) = to_image(Bitmap { width: 1, height: 1, rgba: vec![1, 2, 3, 255] }).unwrap();
        Incoming::Page { id, image, bytes }
    }

    fn bytes() -> Arc<[u8]> {
        Arc::from(&b"%PDF"[..])
    }

    /// The last render request sent: (generation, id, page).
    fn last_render(log: &Rc<RefCell<Log>>) -> Option<(u64, u64, u32)> {
        log.borrow().sent.iter().rev().find_map(|(generation, request)| match request {
            Request::Render { id, page, .. } => Some((*generation, *id, *page)),
            Request::Load(_) => None,
        })
    }

    /// Show a 3-page file and bring its first helper to the first render request; returns its generation.
    fn ready(renderers: &mut PdfRenderers, log: &Rc<RefCell<Log>>, t0: Instant) -> u64 {
        renderers.show(KEY, bytes(), vec![0, 1], 2, W, t0);
        assert!(renderers.tick(t0).is_empty());
        let generation = *log.borrow().spawned.last().unwrap();
        assert!(renderers.handle(msg(generation, hello()), t0).is_empty());
        assert!(matches!(log.borrow().sent.last(), Some((g, Request::Load(_))) if *g == generation));
        let events = renderers.handle(msg(generation, Incoming::Loaded(vec![(612.0, 792.0); 3])), t0);
        assert!(matches!(events.as_slice(), [RendererEvent::Loaded(KEY, sizes)] if sizes.len() == 3));
        assert_eq!(last_render(log), Some((generation, 1, 0)));
        assert_eq!(renderers.status(KEY), Some(FileStatus::Ready));
        assert_eq!(renderers.sizes(KEY).map(<[_]>::len), Some(3));
        generation
    }

    #[test]
    fn hung_helper_is_killed_and_replaced() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        let first = ready(&mut renderers, &log, t0);
        let t9 = t0 + Duration::from_secs(9);
        renderers.show(KEY, bytes(), vec![0, 1], 2, W, t9);
        assert!(renderers.tick(t9).is_empty());
        assert!(log.borrow().killed.is_empty());
        renderers.show(KEY, bytes(), vec![0, 1], 2, W, t0 + Duration::from_secs(10));
        let events = renderers.tick(t0 + Duration::from_secs(10));
        assert!(matches!(events.as_slice(), [RendererEvent::PageFailed(KEY, 0, W)]));
        assert!(renderers.page_failed(KEY, 0, W));
        assert_eq!(log.borrow().killed, vec![first]);
        let second = *log.borrow().spawned.last().unwrap();
        assert_ne!(second, first);
        assert_eq!(log.borrow().spawned.len(), 2);
        // The new helper loads the file again and goes on with the next page.
        renderers.handle(msg(second, hello()), t0 + Duration::from_secs(10));
        renderers.handle(msg(second, Incoming::Loaded(vec![(612.0, 792.0); 3])), t0 + Duration::from_secs(10));
        assert_eq!(last_render(&log), Some((second, 2, 1)));
    }

    #[test]
    fn wrong_build_reports_restart() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        renderers.show(KEY, bytes(), vec![0], 1, W, t0);
        renderers.tick(t0);
        let generation = log.borrow().spawned[0];
        let other = Incoming::Hello { version: protocol::build::VERSION.into(), commit: "other".into() };
        let events = renderers.handle(msg(generation, other), t0);
        assert!(matches!(events.as_slice(), [RendererEvent::WrongBuild(KEY)]));
        assert_eq!(renderers.status(KEY), Some(FileStatus::WrongBuild));
        assert_eq!(log.borrow().killed, vec![generation]);
        assert!(log.borrow().sent.is_empty());
        // Nothing is started again while the file stays on screen.
        renderers.show(KEY, bytes(), vec![0], 1, W, t0 + Duration::from_secs(20));
        assert!(renderers.tick(t0 + Duration::from_secs(20)).is_empty());
        assert_eq!(log.borrow().spawned.len(), 1);
    }

    #[test]
    fn helper_ends_after_30s_off_screen() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        let generation = ready(&mut renderers, &log, t0);
        let events = renderers.handle(msg(generation, page(1, 100)), t0);
        assert!(matches!(events.as_slice(), [RendererEvent::Page(KEY, 0, W, _)]));
        assert!(renderers.page_image(KEY, 0, W).is_some());
        assert!(renderers.any_image(KEY, 0, W).is_some());
        let (generation, id, _) = last_render(&log).unwrap();
        renderers.handle(msg(generation, page(id, 100)), t0);
        // Shown again at 10 s: the 30 s count starts there.
        let t10 = t0 + Duration::from_secs(10);
        renderers.show(KEY, bytes(), vec![0, 1], 2, W, t10);
        assert!(renderers.tick(t10 + Duration::from_secs(29)).is_empty());
        assert!(log.borrow().killed.is_empty());
        assert!(renderers.active());
        renderers.tick(t10 + IDLE_END);
        assert_eq!(log.borrow().killed, vec![generation]);
        assert!(!renderers.active());
        assert!(renderers.page_image(KEY, 0, W).is_none());
        assert!(renderers.any_image(KEY, 1, W).is_none());
        assert_eq!(renderers.status(KEY), None);
    }

    #[test]
    fn stale_generation_is_ignored() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        let first = ready(&mut renderers, &log, t0);
        let t10 = t0 + Duration::from_secs(10);
        renderers.tick(t10);
        let second = *log.borrow().spawned.last().unwrap();
        let sent = log.borrow().sent.len();
        // The killed helper's late messages change nothing.
        for incoming in [hello(), Incoming::Loaded(vec![(612.0, 792.0); 3]), page(1, 100), Incoming::Exited] {
            assert!(renderers.handle(msg(first, incoming), t10).is_empty());
        }
        assert_eq!(log.borrow().spawned, vec![first, second]);
        assert_eq!(log.borrow().killed, vec![first]);
        assert_eq!(log.borrow().sent.len(), sent);
        assert!(renderers.page_image(KEY, 0, W).is_none());
        // The live one still works.
        renderers.handle(msg(second, hello()), t10);
        assert!(matches!(log.borrow().sent.last(), Some((g, Request::Load(_))) if *g == second));
    }

    #[test]
    fn exit_fails_the_page_and_restarts() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        let first = ready(&mut renderers, &log, t0);
        let events = renderers.handle(msg(first, Incoming::Exited), t0);
        assert!(matches!(events.as_slice(), [RendererEvent::PageFailed(KEY, 0, W)]));
        assert_eq!(log.borrow().spawned.len(), 2);
    }

    #[test]
    fn load_failures_are_reported() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        renderers.show(KEY, bytes(), vec![0], 1, W, t0);
        renderers.tick(t0);
        let generation = log.borrow().spawned[0];
        renderers.handle(msg(generation, hello()), t0);
        let events = renderers.handle(msg(generation, Incoming::LoadFailed(LoadFailure::Encrypted)), t0);
        assert!(matches!(events.as_slice(), [RendererEvent::LoadFailed(KEY, LoadFailure::Encrypted)]));
        assert_eq!(log.borrow().killed, vec![generation]);
        // Two crashes while loading give up with a reason.
        let (mut renderers, log) = setup();
        renderers.show(KEY, bytes(), vec![0], 1, W, t0);
        renderers.tick(t0);
        let first = log.borrow().spawned[0];
        assert!(renderers.handle(msg(first, Incoming::Exited), t0).is_empty());
        let second = log.borrow().spawned[1];
        let events = renderers.handle(msg(second, Incoming::Exited), t0);
        assert!(
            matches!(events.as_slice(), [RendererEvent::LoadFailed(KEY, LoadFailure::Broken(why))] if why == CRASHED)
        );
        assert_eq!(renderers.status(KEY), Some(FileStatus::Failed(LoadFailure::Broken(CRASHED.into()))));
        assert_eq!(log.borrow().spawned.len(), 2);
    }

    #[test]
    fn lookahead_shrinks_when_the_cache_is_full() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        // At 4000 px a letter page hits the 16,000,000-pixel cap: 64 MB each, so 4 fit in 256 MiB.
        let width = 4000;
        let big = MAX_PAGE_PIXELS * 4;
        renderers.show(KEY, bytes(), vec![0, 1, 2, 3, 4, 5], 2, width, t0);
        renderers.tick(t0);
        let generation = log.borrow().spawned[0];
        renderers.handle(msg(generation, hello()), t0);
        renderers.handle(msg(generation, Incoming::Loaded(vec![(612.0, 792.0); 8])), t0);
        let mut rendered = Vec::new();
        while let Some((_, id, page_no)) = last_render(&log).filter(|(_, id, _)| *id as usize > rendered.len()) {
            rendered.push(page_no);
            renderers.handle(msg(generation, page(id, big)), t0);
        }
        assert_eq!(rendered, vec![0, 1, 2, 3]);
    }

    /// Answer every render request sent after `answered` with a page of `bytes`; returns how many were answered.
    fn answer_renders(renderers: &mut PdfRenderers, log: &Rc<RefCell<Log>>, answered: &mut usize, bytes: u64) -> usize {
        let pending: Vec<(u64, u64)> = log.borrow().sent[*answered..]
            .iter()
            .filter_map(|(generation, request)| match request {
                Request::Render { id, .. } => Some((*generation, *id)),
                Request::Load(_) => None,
            })
            .collect();
        *answered = log.borrow().sent.len();
        for &(generation, id) in &pending {
            let key = log.borrow().files[&generation];
            renderers.handle(HelperMsg { key, generation, incoming: page(id, bytes) }, Instant::now());
        }
        pending.len()
    }

    /// Bring every spawned helper to Ready with `pages` square pages.
    fn load_all(renderers: &mut PdfRenderers, log: &Rc<RefCell<Log>>, pages: usize, t0: Instant) {
        let generations = log.borrow().spawned.clone();
        for generation in generations {
            let key = log.borrow().files[&generation];
            renderers.handle(HelperMsg { key, generation, incoming: hello() }, t0);
            let sizes = vec![(100.0, 100.0); pages];
            renderers.handle(HelperMsg { key, generation, incoming: Incoming::Loaded(sizes) }, t0);
        }
    }

    #[test]
    fn two_files_do_not_evict_each_other() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        // 49 MB a square page: the two files' 4 visible pages and one look-ahead page fit in 256 MiB, two do not.
        let width = 3500;
        let page_bytes = u64::from(width) * u64::from(width) * 4;
        assert!(5 * page_bytes <= CACHE_BYTES && 6 * page_bytes > CACHE_BYTES);
        let show = |renderers: &mut PdfRenderers, keys: &[u64]| {
            for &key in keys {
                renderers.show(key, bytes(), vec![0, 1, 2, 3, 4, 5], 2, width, t0);
            }
        };
        show(&mut renderers, &[1, 2]);
        renderers.tick(t0);
        load_all(&mut renderers, &log, 8, t0);
        let mut answered = 0;
        let mut renders = 0;
        for _ in 0..50 {
            renders += answer_renders(&mut renderers, &log, &mut answered, page_bytes);
            show(&mut renderers, &[1, 2]);
            renderers.tick(t0);
        }
        assert_eq!(answered, log.borrow().sent.len(), "still rendering after 50 rounds");
        // 4 visible pages and exactly 1 look-ahead page (the first file's, planned first).
        assert_eq!(renders, 5);
        for key in [1, 2] {
            for page in [0, 1] {
                assert!(renderers.page_image(key, page, width).is_some());
            }
        }
        // The look-ahead page went to whichever file loaded first.
        let ahead = |renderers: &PdfRenderers, page| {
            [1, 2].iter().filter(|&&key| renderers.page_image(key, page, width).is_some()).count()
        };
        assert_eq!((ahead(&renderers, 2), ahead(&renderers, 3)), (1, 0));
        let second_had_one = renderers.page_image(2, 2, width).is_some();
        // File 1 leaves the screen: from the second tick on it holds no room, and file 2's look-ahead grows.
        for _ in 0..10 {
            renders += answer_renders(&mut renderers, &log, &mut answered, page_bytes);
            show(&mut renderers, &[2]);
            renderers.tick(t0);
        }
        assert_eq!(answered, log.borrow().sent.len());
        // File 2 now has pages 0-4 (5 pages fit alone): 2 or 3 more renders.
        assert_eq!(renders, if second_had_one { 7 } else { 8 });
        for page in 2..5 {
            assert!(renderers.page_image(2, page, width).is_some());
        }
        assert!(renderers.page_image(2, 5, width).is_none());
    }

    #[test]
    fn old_width_image_stays_until_the_new_one_arrives() {
        let t0 = Instant::now();
        let (mut renderers, log) = setup();
        let generation = ready(&mut renderers, &log, t0);
        renderers.handle(msg(generation, page(1, 100)), t0);
        renderers.handle(msg(generation, page(2, 100)), t0);
        let old = renderers.page_image(KEY, 0, W).unwrap();
        // Zoom: page 0 arrives at the new width, page 1 is still on its way.
        renderers.show(KEY, bytes(), vec![0, 1], 2, 2 * W, t0);
        renderers.tick(t0);
        renderers.handle(msg(generation, page(3, 100)), t0);
        let new = renderers.page_image(KEY, 0, 2 * W).unwrap();
        assert!(Arc::ptr_eq(&renderers.any_image(KEY, 0, W + 10).unwrap(), &old));
        assert!(Arc::ptr_eq(&renderers.any_image(KEY, 0, 2 * W - 10).unwrap(), &new));
        // Another file fills the cache: page 1's old image stays, page 0's (replaced) goes.
        renderers.show(KEY, bytes(), vec![0, 1], 2, 2 * W, t0);
        renderers.show(2, bytes(), vec![0], 1, W, t0);
        renderers.tick(t0);
        let other = *log.borrow().spawned.last().unwrap();
        renderers.handle(HelperMsg { key: 2, generation: other, incoming: hello() }, t0);
        renderers.handle(HelperMsg { key: 2, generation: other, incoming: Incoming::Loaded(vec![(612.0, 792.0)]) }, t0);
        renderers.handle(HelperMsg { key: 2, generation: other, incoming: page(1, CACHE_BYTES) }, t0);
        assert!(renderers.page_image(KEY, 0, W).is_none());
        assert!(renderers.page_image(KEY, 1, W).is_some());
        assert!(renderers.any_image(KEY, 1, 2 * W).is_some());
        // Page 1 arrives at the new width: the old one may go now.
        renderers.handle(msg(generation, page(4, 100)), t0);
        assert!(renderers.page_image(KEY, 1, W).is_none());
        assert!(renderers.page_image(KEY, 1, 2 * W).is_some());
    }

    #[test]
    fn spawn_error_has_its_own_reason() {
        let t0 = Instant::now();
        let mut renderers = PdfRenderers::with_spawner(Box::new(|_, _, _| Err(io::Error::other("missing"))));
        renderers.show(KEY, bytes(), vec![0], 1, W, t0);
        let events = renderers.tick(t0);
        assert!(
            matches!(events.as_slice(), [RendererEvent::LoadFailed(KEY, LoadFailure::Broken(why))] if why == NOT_STARTED)
        );
        assert_eq!(renderers.status(KEY), Some(FileStatus::Failed(LoadFailure::Broken(NOT_STARTED.into()))));
        assert!(renderers.tick(t0).is_empty());
    }

    #[test]
    fn page_becomes_bgra() {
        let (image, bytes) = to_image(Bitmap { width: 2, height: 1, rgba: vec![1, 2, 3, 255, 4, 5, 6, 255] }).unwrap();
        assert_eq!(bytes, 8);
        assert_eq!(image.as_bytes(0), Some(&[3, 2, 1, 255, 6, 5, 4, 255][..]));
        assert!(to_image(Bitmap { width: 2, height: 2, rgba: vec![0; 4] }).is_none());
    }

    #[test]
    fn file_key_follows_the_version() {
        let local = HostId::local();
        let path = Path::new("/tmp/a.pdf");
        assert_eq!(file_key(&local, path, 1), file_key(&local, path, 1));
        assert_ne!(file_key(&local, path, 1), file_key(&local, path, 2));
        assert_ne!(file_key(&local, path, 1), file_key(&local, Path::new("/tmp/b.pdf"), 1));
    }

    // Linux only: reaping is checked through /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn kill_reaps_a_real_child() {
        let command =
            HelperCommand { program: "/bin/sh".into(), args: vec!["-c".into(), "exec cat >/dev/null".into()] };
        let (tx, rx) = async_channel::unbounded();
        let mut io = command.spawn(KEY, 3, tx).unwrap();
        let pid = io.pid();
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        io.send(&Request::Render { id: 1, page: 0, width_px: W }).unwrap();
        io.kill();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        let msg = rx.recv_blocking().unwrap();
        assert_eq!((msg.key, msg.generation), (KEY, 3));
        assert!(matches!(msg.incoming, Incoming::Exited));
        assert!(io.send(&Request::Render { id: 2, page: 0, width_px: W }).is_err());
    }
}
