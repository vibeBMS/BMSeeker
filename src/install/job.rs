//! Downloads' jobs on the model of [`crate::net::job`] (its types are
//! named here too).
//!
//! [`Acquire`]: one link to its file (the link resolved through the hosts,
//! a page reached through redirects opened from where it ended, a page's
//! other links tried when its file does not come, Google Drive's quota told
//! apart from a page).

use super::entry::{Asker, Claim, Had};
use super::{Batch, Done, Failure, Tries};
use crate::fs::{Blob, Store};
use crate::hosts::{Context, Fetch, Link, Resolver, Want};
use crate::library::Library;
pub use crate::net::job::{run_job, Driver, Effect, Fed, Job, Served, Step, TaskJob, Unserved};
use crate::net::job::{Again, Target};
use crate::net::{BoxTask, NetError, Task};
use crate::sources::{Query, Sources};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What [`Acquire`] got: the file, its name (where the host told it, else
/// the server's or the URL's, else `download`; one file name, no path:
/// [`safe_name`](super::safe_name)) and its first bytes.
#[derive(Debug)]
pub struct Got {
    pub blob: Blob,
    pub name: String,
    pub head: Vec<u8>,
}

/// Times a download's redirects may lead it to another host.
pub(crate) const MOVES: u8 = 2;

/// The files whose download failed, and why: another link that leads to
/// one (a venue's page naming the links its event's index named, a
/// source's link to the work a table links) fails at once, not after the
/// host's timeout again. Each with the round it failed in: a job of a
/// later round tries it again ([`Session::again`](super::Session::again)).
pub(crate) type Dead = Arc<Mutex<HashMap<crate::hosts::DownloadKey, (NetError, u64)>>>;

/// One link to its file ([`Got`]); a link that is a page for a browser:
/// [`Fetch::Page`].
pub struct Acquire {
    cx: Context,
    want: Option<Want>,
    any: bool,
    slot: PathBuf,
    /// The link resolved through the hosts (its requests asked again
    /// after a wait).
    r: TaskJob<Resolver>,
    /// The file being downloaded, once resolved.
    target: Option<Target>,
    moves: u8,
    /// The download's waits.
    again: Again,
    /// The link is the file's own ([`Acquire::plain`]).
    plain: bool,
    dead: Dead,
    /// The round of the job it is for (what failed in an earlier one is
    /// tried again).
    round: u64,
}

impl Acquire {
    /// The file `link` leads to for the song `want` (a folder's link: its
    /// archive), natively into `slot`; `any`: a file that is not an
    /// archive too, if it is not a page (a chart, a movie).
    pub(crate) fn new(
        link: &str,
        want: Option<Want>,
        any: bool,
        slot: PathBuf,
        cx: &Context,
    ) -> Acquire {
        Acquire {
            r: TaskJob::new(Resolver::new(link, want.clone(), cx)),
            cx: cx.clone(),
            want,
            any,
            slot,
            target: None,
            moves: 0,
            again: Again::default(),
            plain: false,
            dead: Default::default(),
            round: 0,
        }
    }

    /// A file in `dead` failing at once (for a job of `round`: one that
    /// failed in it or later); one whose download fails put there.
    pub(crate) fn dead(self, dead: Dead, round: u64) -> Acquire {
        Acquire {
            dead,
            round,
            ..self
        }
    }

    /// The file `url` itself (a mirror's), not through the hosts: whatever
    /// it is (a server's passing failure tried again).
    pub(crate) fn plain(url: &str, slot: PathBuf, cx: &Context) -> Acquire {
        Acquire {
            plain: true,
            ..Acquire::new(url, None, true, slot, cx)
        }
    }

    /// What the resolver came to: its file downloaded; else the next link
    /// its page named, one after another while each fails at once.
    fn resolved(&mut self, mut step: Step<Result<Target, Fetch>>) -> Step<Result<Got, Fetch>> {
        loop {
            self.cx.at(self.r.task.link());
            let e = match step {
                Step::Do(e) => return Step::Do(e),
                Step::Done(Ok(t)) => {
                    let dead = self.dead.lock().unwrap();
                    let failed = (dead.get(&dead_key(&t)))
                        .filter(|(_, round)| *round >= self.round)
                        .map(|(e, _)| e.clone());
                    drop(dead);
                    let Some(e) = failed else {
                        self.again = Again::default();
                        return self.download(t);
                    };
                    Fetch::Failed(e)
                }
                Step::Done(Err(e)) => e,
            };
            step = match self.retry(e, None) {
                Ok(step) => step,
                Err(e) => return Step::Done(Err(e)),
            };
        }
    }

    fn download(&mut self, target: Target) -> Step<Result<Got, Fetch>> {
        let slot = self.slot.clone();
        self.target = Some(target.clone());
        Step::Do(Effect::Download { target, slot })
    }

    /// The file `t` came: what it is.
    fn served(&mut self, s: Served, t: Target) -> Step<Result<Got, Fetch>> {
        let empty = s.head.is_empty();
        let page = empty || is_page(&s.head);
        let kept = self.plain || crate::unpack::sniff(&s.head).is_some();
        if !kept && !(self.any && !page) {
            // (a file wanted as it is that came empty is no page either)
            let e = if self.any && empty {
                Fetch::Failed(NetError::Other("the file is empty".into()))
            } else if crate::hosts::drive_quota(&s.head) {
                Fetch::Failed(NetError::Other(crate::hosts::DRIVE_QUOTA.into()))
            } else {
                Fetch::Page
            };
            let moved = s.at.filter(|u| *u != t.url);
            return self.failed(e, moved);
        }
        // (a host's and a server's name: whatever they said)
        let safe = |n: Option<String>| n.as_deref().and_then(super::file_name_of);
        let name = safe(t.name)
            .or_else(|| safe(s.name))
            .or_else(|| safe(crate::hosts::url_file_name(&t.url)))
            .unwrap_or_else(|| "download".into());
        Step::Done(Ok(Got {
            blob: s.blob,
            name,
            head: s.head,
        }))
    }

    /// The file `t` did not come: again after a wait, else as a page or a
    /// failure.
    fn unserved(&mut self, u: Unserved, t: Target) -> Step<Result<Got, Fetch>> {
        if let Some(wait) = self.again.after(&u.error).filter(|_| !self.cx.cancelled()) {
            self.target = Some(t);
            return Step::Do(wait);
        }
        if u.error == NetError::Cancelled {
            return self.failed(Fetch::Failed(u.error), None);
        }
        // (a refusal is no page: the service is skipped)
        if self.cx.failures_are_pages && !matches!(u.error, NetError::Refused(_)) {
            let moved = u.at.filter(|a| *a != t.url);
            return self.failed(Fetch::Page, moved);
        }
        let mut dead = self.dead.lock().unwrap();
        let key = dead_key(&t);
        let round = dead
            .get(&key)
            .map_or(self.round, |(_, r)| self.round.max(*r));
        dead.insert(key, (u.error.clone(), round));
        drop(dead);
        self.failed(Fetch::Failed(u.error), None)
    }

    /// What failed (`moved`: a page reached through redirects ended
    /// there): opened from where it ended, if a host there knows its way;
    /// else the next link its page named; else the end.
    fn failed(&mut self, e: Fetch, moved: Option<String>) -> Step<Result<Got, Fetch>> {
        match self.retry(e, moved) {
            Ok(step) => self.resolved(step),
            Err(e) => Step::Done(Err(e)),
        }
    }

    /// [`Acquire::failed`]'s way on: the resolver started again, else
    /// what it ends with.
    fn retry(
        &mut self,
        e: Fetch,
        moved: Option<String>,
    ) -> Result<Step<Result<Target, Fetch>>, Fetch> {
        let cancelled = self.cx.cancelled();
        let hosts = &self.cx.hosts;
        let rehost = moved.filter(|u| {
            let host = Link::parse(u, 0).and_then(|l| hosts.find(&l).map(|h| h.name()));
            host.is_some_and(|h| h != "direct" && h != self.r.task.host())
        });
        match (e, rehost) {
            (Fetch::Page, Some(u)) if !cancelled && self.moves < MOVES => {
                self.moves += 1;
                self.r = TaskJob::new(Resolver::new(&u, self.want.clone(), &self.cx));
                Ok(self.r.start())
            }
            // a mirror the page named, when this file did not come
            (_, _) if !cancelled && self.r.task.try_next() => {
                self.cx.stage(crate::progress::Stage::Finding);
                Ok(self.r.start())
            }
            (e, _) => Err(e),
        }
    }
}

fn dead_key(t: &Target) -> crate::hosts::DownloadKey {
    crate::hosts::DownloadKey::of_file(&t.url)
}

/// Whether a file's first bytes are a page's.
fn is_page(head: &[u8]) -> bool {
    head.trim_ascii_start().starts_with(b"<")
}

impl Job for Acquire {
    type Output = Result<Got, Fetch>;
    fn start(&mut self) -> Step<Self::Output> {
        self.cx.stage(crate::progress::Stage::Finding);
        if self.plain {
            let target = match Link::parse(self.r.task.link(), 0) {
                Some(l) => Ok(Target::url(l.url)),
                None => Err(Fetch::Failed(crate::hosts::NOT_WEB.into())),
            };
            return self.resolved(Step::Done(target));
        }
        let step = self.r.start();
        self.resolved(step)
    }
    fn feed(&mut self, fed: Fed) -> Step<Self::Output> {
        let step = match (fed, self.target.take()) {
            (Fed::Downloaded(Ok(s)), Some(t)) => return self.served(s, t),
            (Fed::Downloaded(Err(u)), Some(t)) => return self.unserved(u, t),
            (Fed::Woke, Some(t)) => return self.download(t),
            // (cancelled: not asked again after a wait)
            (Fed::Http(Err(e)), None) if self.cx.cancelled() => {
                let next = self.r.task.feed(Err(e));
                self.r.asked(next)
            }
            (fed, _) => self.r.feed(fed),
        };
        self.resolved(step)
    }
}

/// One of [`Files`]' links.
#[derive(Clone, Debug, PartialEq)]
pub struct FileLink {
    pub url: String,
    /// The file's own link (a mirror's: `Acquire::plain`), else an
    /// author's (through the hosts).
    pub plain: bool,
}

/// Why [`Files`] ended without them all: which link, and what it came to.
#[derive(Clone, Debug, PartialEq)]
pub struct Missed {
    pub index: usize,
    pub url: String,
    pub fetch: Fetch,
}

/// Several links' files, one after another (natively into `<slots>-<i>`):
/// all of them, or where the first that did not come stopped it.
pub struct Files {
    cx: Context,
    links: Vec<FileLink>,
    slots: PathBuf,
    got: Vec<Got>,
    current: Option<Acquire>,
}

impl Files {
    /// `links` in order, natively into files named after `slots`.
    pub fn new(links: Vec<FileLink>, slots: PathBuf, cx: &Context) -> Files {
        Files {
            cx: cx.clone(),
            links,
            slots,
            got: Vec::new(),
            current: None,
        }
    }

    /// Where the `i`th file goes (natively).
    pub fn slot(slots: &std::path::Path, i: usize) -> PathBuf {
        let mut name = slots.file_name().unwrap_or_default().to_os_string();
        name.push(format!("-{i}.part"));
        slots.with_file_name(name)
    }

    /// The next file's job started, or the end.
    fn next(&mut self) -> Step<Result<Vec<Got>, Missed>> {
        let i = self.got.len();
        let Some(link) = self.links.get(i) else {
            return Step::Done(Ok(std::mem::take(&mut self.got)));
        };
        let slot = Files::slot(&self.slots, i);
        let mut a = match link.plain {
            true => Acquire::plain(&link.url, slot, &self.cx),
            false => Acquire::new(&link.url, None, false, slot, &self.cx),
        };
        let step = a.start();
        self.current = Some(a);
        self.went(step)
    }

    fn went(&mut self, step: Step<Result<Got, Fetch>>) -> Step<Result<Vec<Got>, Missed>> {
        match step {
            Step::Do(e) => Step::Do(e),
            Step::Done(Ok(g)) => {
                self.got.push(g);
                self.current = None;
                self.next()
            }
            Step::Done(Err(fetch)) => {
                let index = self.got.len();
                Step::Done(Err(Missed {
                    index,
                    url: self.links[index].url.clone(),
                    fetch,
                }))
            }
        }
    }
}

impl Job for Files {
    type Output = Result<Vec<Got>, Missed>;
    fn start(&mut self) -> Step<Self::Output> {
        self.next()
    }
    fn feed(&mut self, fed: Fed) -> Step<Self::Output> {
        let step = match self.current.as_mut() {
            Some(a) => a.feed(fed),
            None => return Step::Done(Ok(std::mem::take(&mut self.got))),
        };
        self.went(step)
    }
}

/// What [`Install`] came to, and the library and batch it was given back
/// (what came in added).
pub struct Installed {
    pub done: Vec<Done>,
    pub lib: Library,
    pub batch: Batch,
}

/// A link being tried.
struct Trying {
    acquire: Acquire,
    link: String,
    key: crate::hosts::DownloadKey,
    check: bool,
    /// A chart's own link: the chart's file name.
    chart: Option<String>,
    job: PathBuf,
}

/// What [`Install`] waits for.
enum Doing {
    Nothing,
    /// A source's links.
    Finding(TaskJob<BoxTask<Vec<String>>>),
    Trying(Box<Trying>),
    /// Another job of the batch downloading the next link's file
    /// ([`Claim::Busy`]): asked again when woken.
    Waiting,
}

/// The wait before a file another job downloads is asked for again.
pub(crate) const BUSY_WAIT: Duration = Duration::from_millis(500);

/// Times a file another job downloads is asked for, [`BUSY_WAIT`] apart
/// (ten minutes), while that job shows no life (the same job, the bytes
/// its progress counts unmoved), before this one takes it to be gone (kept,
/// never fed nor dropped) and downloads the file itself: far longer than a
/// download goes without data ([`STALL_MS`]) or waits to ask again. (A
/// driver that counts no bytes, as a web page's may not: ten minutes from
/// when this job first found that one downloading it.)
///
/// [`STALL_MS`]: crate::hosts::STALL_MS
pub(crate) const BUSY_ASKS: u32 = 1200;

/// A job's wait for a file another job downloads ([`Claim::Busy`]): that
/// job and the bytes it had when last asked, the times asked since either
/// changed, and, when this job took the file over and its own download
/// failed while the other may still bring it, what that came to (said if
/// the other too shows no life: the file is not taken over twice).
#[derive(Default)]
struct Wait {
    holder: u64,
    bytes: u64,
    asks: u32,
    failed: Option<Vec<Done>>,
}

/// A song (or its separate chart: `q.diff`) from its own links in order,
/// then those each source finds (asked one after another, only while
/// nothing has come in): each link's file ([`Acquire`]; a chart's own link
/// as it is) into the library ([`super::take`]), until one brings it in
/// (`Tries`). A file the batch has had is not downloaded again, nor one
/// another job of the batch downloads (it waits for it: [`Batch::claim`]);
/// what another job's take of it brought of this one's chart is this
/// link's outcome.
/// Natively each download passes through a folder of its own in
/// `downloads` (`.job-…`).
pub struct Install {
    store: Arc<dyn Store + Send + Sync>,
    downloads: PathBuf,
    pub(super) lib: Library,
    pub(super) batch: Batch,
    /// The job it is of, as the batch's claims name it (0: a job alone).
    pub(super) id: u64,
    /// The round the job is of ([`Asker::round`]).
    pub(super) round: u64,
    /// An entry's chart (its hashes): when another job brings it in, this
    /// one ends ([`Done::Owned`]).
    chart: Vec<String>,
    /// While another job downloads the next link's file.
    wait: Option<Wait>,
    q: Query,
    sources: Sources,
    pub(super) cx: Context,
    links: VecDeque<String>,
    /// The links in `links` were found by name (what they bring must hold
    /// the chart).
    checked: bool,
    next_source: usize,
    doing: Doing,
    tried: HashSet<crate::hosts::DownloadKey>,
    tries: Tries,
}

impl Install {
    /// The song `q` from its own links `own` into `lib` (natively through
    /// `downloads`); no source asked, nothing had.
    pub fn new(
        store: Arc<dyn Store + Send + Sync>,
        downloads: PathBuf,
        lib: Library,
        q: Query,
        own: Vec<String>,
        cx: &Context,
    ) -> Install {
        Install {
            store,
            downloads,
            lib,
            batch: Batch::default(),
            id: 0,
            round: 0,
            chart: Vec::new(),
            wait: None,
            q,
            sources: Sources::default(),
            cx: cx.clone(),
            links: own.into(),
            checked: false,
            next_source: 0,
            doing: Doing::Nothing,
            tried: HashSet::new(),
            tries: Tries::default(),
        }
    }

    /// The sources asked, in order, when its own links bring nothing.
    pub fn sources(mut self, sources: Sources) -> Install {
        self.sources = sources;
        self
    }

    /// What the run has had (a table's missing charts).
    pub(crate) fn batch(mut self, batch: Batch) -> Install {
        self.batch = batch;
        self
    }

    /// This install's library, batch and job, for the song `q` from `own`
    /// and then `sources`; ended once the library has the chart of one of
    /// `chart`'s hashes.
    pub(super) fn again(
        &mut self,
        q: Query,
        own: Vec<String>,
        sources: Sources,
        chart: Vec<String>,
    ) {
        let next = Install::new(
            self.store.clone(),
            std::mem::take(&mut self.downloads),
            std::mem::take(&mut self.lib),
            q,
            own,
            &self.cx,
        );
        *self = Install {
            id: self.id,
            round: self.round,
            chart,
            ..next.batch(std::mem::take(&mut self.batch)).sources(sources)
        };
    }

    /// `done`, the library and the batch handed back.
    pub(super) fn installed(&mut self, done: Vec<Done>) -> Installed {
        Installed {
            done,
            lib: std::mem::take(&mut self.lib),
            batch: std::mem::take(&mut self.batch),
        }
    }

    /// The next link, else the next source's, else the end: one after
    /// another, however many end without a request.
    pub(super) fn next(&mut self) -> Step<Vec<Done>> {
        loop {
            if let Some(step) = self.next_one() {
                return step;
            }
        }
    }

    /// The next link's or source's job started: what it asks, or the end;
    /// `None` when it ended at once and the next is to be started.
    fn next_one(&mut self) -> Option<Step<Vec<Done>>> {
        loop {
            if self.cx.cancelled() {
                return Some(Step::Done(vec![Done::Failed(NetError::Cancelled.into())]));
            }
            // another job brought it in (a pack of several entries' charts)
            if let Some(dir) = super::entry::holding(&self.lib, &self.chart) {
                return Some(Step::Done(vec![Done::Owned(dir)]));
            }
            let Some(link) = self.links.pop_front() else {
                break;
            };
            let key = Batch::key(&link, &self.q);
            if self.tried.contains(&key) {
                continue;
            }
            // (one whose own download of the file failed does not take it
            // over again)
            let stale = (self.wait.as_ref())
                .filter(|w| w.asks >= BUSY_ASKS && w.failed.is_none())
                .map(|w| (w.holder, w.bytes));
            let shared = match self.batch.claim(&key, &self.asker(), &self.q, stale) {
                Claim::Busy { holder, bytes } => {
                    let w = self.wait.get_or_insert_with(Wait::default);
                    if (w.holder, w.bytes) != (holder, bytes) {
                        (w.holder, w.bytes, w.asks) = (holder, bytes, 0);
                    }
                    if w.asks < BUSY_ASKS {
                        w.asks += 1;
                        self.cx.stage(crate::progress::Stage::Waiting);
                        self.links.push_front(link);
                        self.doing = Doing::Waiting;
                        return Some(Step::Do(Effect::Sleep(BUSY_WAIT)));
                    }
                    let failed = self.wait.take().and_then(|w| w.failed);
                    self.tried.insert(key);
                    match self.tries.record(failed.unwrap_or_default()) {
                        Some(done) => return Some(Step::Done(done)),
                        None => continue,
                    }
                }
                Claim::Had(had) => {
                    self.wait = None;
                    self.tried.insert(key);
                    match self.tries.record(self.had(link, had)) {
                        Some(done) => return Some(Step::Done(done)),
                        None => continue,
                    }
                }
                Claim::Mine => true,
                Claim::Taken => false,
            };
            self.wait = None;
            self.tried.insert(key.clone());
            let check = self.checked && crate::chart::md5_key(&self.q.md5).is_some();
            super::sweep(&*self.store, &self.downloads);
            let job = self.downloads.join(format!(".job-{}", super::unique()));
            if let Err(e) = self.store.create_new_dir(&job) {
                self.batch.release(self.id);
                let failed = Failure::Other(format!("{}: {e}", job.display()));
                self.tries.record(vec![Done::Failed(failed)]);
                continue;
            }
            let chart = crate::links::chart_link(&link).then(|| super::chart_name(&link));
            let acquire = match &chart {
                Some(name) => Acquire::plain(&link, job.join(name), &self.cx),
                None => {
                    // the song's own link may be a pack of many songs: its archive
                    let want = (!self.q.diff).then(|| self.q.want.clone());
                    Acquire::new(&link, want, false, job.join("download"), &self.cx)
                }
            };
            // (taken over: its failure is not the file's while the other
            // job may still bring it)
            let mut acquire = match shared {
                true => acquire.dead(self.batch.dead.clone(), self.round),
                false => acquire,
            };
            let step = acquire.start();
            let t = Trying {
                acquire,
                link,
                key,
                check,
                chart,
                job,
            };
            return self.acquiring(Box::new(t), step);
        }
        // the sources' links, one source after another
        let source = self.sources.iter().nth(self.next_source);
        let Some(source) = source.filter(|_| !self.cx.cancelled()) else {
            return Some(Step::Done(std::mem::take(&mut self.tries).end()));
        };
        self.next_source += 1;
        self.checked = source.checked();
        self.cx.at(source.name());
        let mut find = TaskJob::new(source.find(&self.q));
        let step = find.start();
        self.finding(find, step)
    }

    /// What a source's task came to: what it asks; else, its links taken
    /// (the web links of its list, as many as a page's: [`web_links`]),
    /// `None`.
    ///
    /// [`web_links`]: crate::hosts::web_links
    fn finding(
        &mut self,
        find: TaskJob<BoxTask<Vec<String>>>,
        step: Step<Vec<String>>,
    ) -> Option<Step<Vec<Done>>> {
        match step {
            Step::Do(e) => {
                self.doing = Doing::Finding(find);
                Some(Step::Do(e))
            }
            Step::Done(found) => {
                self.links = crate::hosts::web_links(found).into();
                None
            }
        }
    }

    /// What a link's job came to: what it asks, or the end; `None` when the
    /// next link is to be tried.
    fn acquiring(
        &mut self,
        t: Box<Trying>,
        step: Step<Result<Got, Fetch>>,
    ) -> Option<Step<Vec<Done>>> {
        let got = match step {
            Step::Do(e) => {
                self.doing = Doing::Trying(t);
                return Some(Step::Do(e));
            }
            Step::Done(got) => got,
        };
        let done = match got {
            // a page where a chart was expected
            Ok(g) if t.chart.is_some() && is_page(&g.head) => vec![Done::Page(t.link.clone())],
            Ok(g) => {
                self.cx.stage(crate::progress::Stage::Unpacking);
                let file = t.chart.unwrap_or_else(|| "download".into());
                let mut req = super::request(&self.q, t.check, Some(file), &self.cx.config);
                req.also = self.batch.also(&self.q);
                req.progress = self.cx.progress.clone();
                super::take(&*self.store, g.blob, &req, &self.downloads, &mut self.lib)
            }
            Err(Fetch::Page) => vec![Done::Page(t.link.clone())],
            Err(Fetch::Failed(e)) => vec![Done::Failed(e.into())],
        };
        self.store.remove_dir(&t.job);
        let back = (self.batch).tried(&self.asker(), t.key.clone(), &self.q, &done);
        if back && !self.cx.cancelled() {
            // the job it took the file over from may still bring it
            self.tried.remove(&t.key);
            self.links.push_front(t.link);
            self.wait = Some(Wait {
                failed: Some(done),
                ..Default::default()
            });
            return None;
        }
        self.tries.record(done).map(Step::Done)
    }

    /// `step`, else the next link's.
    fn or_next(&mut self, step: Option<Step<Vec<Done>>>) -> Step<Vec<Done>> {
        match step {
            Some(step) => step,
            None => self.next(),
        }
    }

    /// This job as the batch knows it.
    fn asker(&self) -> Asker {
        Asker {
            id: self.id,
            round: self.round,
            progress: self.cx.progress.clone(),
        }
    }

    /// What another job's take of `link`'s file came to (`had`) for this
    /// job: a page is a page; what it brought, this job's chart if it was
    /// among it ([`Install::found`]); else nothing for it.
    fn had(&self, link: String, had: Had) -> Vec<Done> {
        let found = match had {
            Had::Page => Some(Done::Page(link)),
            Had::Nothing => None,
            Had::Brought(done) => self.found(&done),
        };
        vec![found.unwrap_or(Done::Failed(Failure::Downloaded))]
    }

    /// This job's chart in what another job's take brought (`done`; one in
    /// the library ended it already): waiting for its song, by its hashes;
    /// without a hash, a song's folder that came holding a chart of its
    /// song, as this job's own take of the file would find it
    /// ([`Done::Owned`]).
    fn found(&self, done: &[Done]) -> Option<Done> {
        let fs = &*self.store;
        let hashes: Vec<&String> = (self.chart.iter().chain([&self.q.md5]))
            .filter(|h| !h.is_empty())
            .collect();
        if !hashes.is_empty() {
            let ours = |p: &std::path::Path| {
                crate::chart::read(fs, p).is_some_and(|b| {
                    let (md5, sha256) = (super::md5_hex(&b), crate::chart::sha256_hex(&b));
                    (hashes.iter())
                        .any(|h| h.eq_ignore_ascii_case(&md5) || h.eq_ignore_ascii_case(&sha256))
                })
            };
            let waiting = |d: &&Done| matches!(d, Done::Waiting(p) if ours(p));
            return done.iter().find(waiting).cloned();
        }
        let song = crate::chart::ChartInfo {
            title: self.q.want.title.clone(),
            artist: self.q.want.artist.clone(),
            ..Default::default()
        };
        let songs = self.lib.song_folders_like(&[song]);
        done.iter().find_map(|d| {
            let dir = match d {
                Done::Added(dir, _) | Done::Owned(dir) => dir.as_path(),
                Done::Placed(p) => p.parent()?,
                _ => return None,
            };
            let song = songs.iter().find(|s| s.starts_with(dir))?;
            Some(Done::Owned(song.clone()))
        })
    }

    /// What the effect asked for came to.
    pub(super) fn fed(&mut self, fed: Fed) -> Step<Vec<Done>> {
        match std::mem::replace(&mut self.doing, Doing::Nothing) {
            Doing::Finding(mut f) => {
                let step = f.feed(fed);
                let then = self.finding(f, step);
                self.or_next(then)
            }
            Doing::Trying(mut t) => {
                let step = t.acquire.feed(fed);
                let then = self.acquiring(t, step);
                self.or_next(then)
            }
            Doing::Waiting => self.next(),
            Doing::Nothing => {
                debug_assert!(false, "fed with nothing asked");
                self.next()
            }
        }
    }
}

impl Job for Install {
    type Output = Installed;
    fn start(&mut self) -> Step<Installed> {
        self.next().map(|done| self.installed(done))
    }
    fn feed(&mut self, fed: Fed) -> Step<Installed> {
        self.fed(fed).map(|done| self.installed(done))
    }
}

#[cfg(test)]
pub(crate) mod tests;
