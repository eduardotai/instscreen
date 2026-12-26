//! A share being opened on a worker thread, so the window stays alive while the GPU, the encoder
//! or the camera take their time (0.2 to 5 s).

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, channel};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use crate::capture::Source;

/// What to do once a deferred share has actually started (or failed).
pub(super) enum PostStart {
    /// Copy the new share's link, with an optional toast.
    CopyLink { toast: Option<String> },
    /// Answer the browser companion's start request.
    Companion {
        reply: SyncSender<Result<crate::companion::SessionInfo, String>>,
    },
}

/// What `App` keeps about the share being opened.
pub(super) struct Pending {
    pub(super) source: Source,
    /// True until the call that started it had its chance to register `post`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fresh: bool,
    pub(super) post: Option<PostStart>,
}

impl Pending {
    pub(super) fn new(source: Source) -> Self {
        Self {
            source,
            fresh: true,
            post: None,
        }
    }
}

/// Opens one `T` at a time in the background. Nothing here waits for the worker, and what it opens
/// after a cancel (or after this is dropped) is closed at once and never handed over.
pub(super) struct Starting<T, M> {
    job: Option<(Job<T>, M)>,
    /// Held while opening: quick Start / Stop clicks must not pile up encoders.
    turn: Arc<Mutex<()>>,
}

struct Job<T> {
    rx: Receiver<Result<T, String>>,
    cancel: Arc<AtomicBool>,
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Relaxed);
    }
}

impl<T, M> Default for Starting<T, M> {
    fn default() -> Self {
        Self {
            job: None,
            turn: Arc::default(),
        }
    }
}

impl<T: Send + 'static, M> Starting<T, M> {
    /// A cancelled start can sit on a missing camera for 5 s: the next one goes ahead after this.
    const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 30 } else { 2000 });

    /// Ignored while another one is pending. `open` gets the cancel flag; `wake` runs once the
    /// result is ready to `poll`.
    pub(super) fn begin(
        &mut self,
        meta: M,
        open: impl FnOnce(Arc<AtomicBool>) -> Result<T, String> + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) {
        if self.pending() {
            return;
        }
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (c2, turn) = (cancel.clone(), self.turn.clone());
        // A failed spawn drops `tx`, which `poll` reports.
        let _ = std::thread::Builder::new()
            .name("instscreen-start".into())
            .spawn(move || {
                let asked = Instant::now();
                let _turn = loop {
                    if c2.load(Relaxed) {
                        return;
                    }
                    match turn.try_lock() {
                        Ok(g) => break Some(g),
                        Err(TryLockError::Poisoned(p)) => break Some(p.into_inner()),
                        Err(_) if asked.elapsed() > Self::PATIENCE => break None,
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                };
                // Cancelled in the meantime: the send fails and drops the share right here.
                let _ = tx.send(open(c2));
                wake();
            });
        self.job = Some((Job { rx, cancel }, meta));
    }

    pub(super) fn pending(&self) -> bool {
        self.job.is_some()
    }

    pub(super) fn pending_mut(&mut self) -> Option<&mut M> {
        self.job.as_mut().map(|(_, m)| m)
    }

    pub(super) fn cancel(&mut self) -> Option<M> {
        self.job.take().map(|(_, m)| m)
    }

    /// The result, once there is one. A worker that died counts as a failed start.
    pub(super) fn poll(&mut self) -> Option<(M, Result<T, String>)> {
        let r = match self.job.as_ref()?.0.rx.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(r) => r,
            Err(TryRecvError::Disconnected) => {
                Err("Não deu para começar a transmitir. Tente de novo.".into())
            }
        };
        self.job.take().map(|(_, m)| (m, r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    const LONG: Duration = Duration::from_secs(20);

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let t = Instant::now();
        while !done() {
            assert!(t.elapsed() < LONG, "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Stands for an open share: counted while it exists.
    #[derive(Debug)]
    struct Share {
        id: usize,
        open: Arc<AtomicUsize>,
    }
    impl Share {
        fn new(id: usize, open: &Arc<AtomicUsize>) -> Self {
            open.fetch_add(1, SeqCst);
            let open = open.clone();
            Self { id, open }
        }
    }
    impl Drop for Share {
        fn drop(&mut self) {
            self.open.fetch_sub(1, SeqCst);
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Opener {
        Quick,
        Slow(u64),
        /// Opens, then hangs until the very end, deaf to the cancel (a driver, a missing camera).
        Stuck,
        Fails,
        Panics,
    }

    #[derive(Clone, Debug)]
    enum Op {
        Start(Opener),
        /// The Cancelar button.
        Cancel,
        /// Stop, tray and hotkey: ends the live share and any start.
        Stop,
        /// The shared window closed: ends the live share only.
        SourceClosed,
        Frame,
        Wait(u64),
    }

    fn op() -> impl Strategy<Value = Op> {
        let opener = prop_oneof![
            3 => Just(Opener::Quick),
            3 => (1..15u64).prop_map(Opener::Slow),
            1 => Just(Opener::Stuck),
            1 => Just(Opener::Fails),
            1 => Just(Opener::Panics),
        ];
        prop_oneof![
            4 => opener.prop_map(Op::Start),
            1 => Just(Op::Cancel),
            2 => Just(Op::Stop),
            1 => Just(Op::SourceClosed),
            4 => Just(Op::Frame),
            4 => (1..25u64).prop_map(Op::Wait),
        ]
    }

    type Ui = Starting<Share, (usize, Opener)>;

    fn begin(ui: &mut Ui, id: usize, how: Opener, open: &Arc<AtomicUsize>, hang: &Arc<AtomicBool>) {
        let (open, hang) = (open.clone(), hang.clone());
        let work = move |_: Arc<AtomicBool>| {
            let share = Share::new(id, &open);
            match how {
                Opener::Quick => {}
                Opener::Slow(ms) => std::thread::sleep(Duration::from_millis(ms)),
                Opener::Stuck => until("the test never let go", || !hang.load(SeqCst)),
                Opener::Fails => return Err("câmera em uso".into()),
                // Unwinds without the panic hook, so the test log stays readable.
                Opener::Panics => std::panic::resume_unwind(Box::new("driver")),
            }
            Ok(share)
        };
        ui.begin((id, how), work, || ());
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() })]

        /// Any order of clicks, whatever the driver does. A stuck opener hangs until all the clicks
        /// are through, so a click that waited for it would hit the time limit.
        #[test]
        fn no_order_of_clicks_leaves_a_share_behind(ops in prop::collection::vec(op(), 1..40)) {
            let open = Arc::new(AtomicUsize::new(0));
            let hang = Arc::new(AtomicBool::new(true));
            let mut ui = Ui::default();
            let mut live: Option<Share> = None;
            // The start the person is waiting for; everything else must stay dark.
            let mut wanted: Option<usize> = None;
            for (id, op) in ops.into_iter().enumerate() {
                match op {
                    Op::Start(how) if live.is_none() => {
                        begin(&mut ui, id, how, &open, &hang);
                        wanted = wanted.or(Some(id));
                    }
                    Op::Start(_) => {}
                    Op::Cancel | Op::Stop => {
                        prop_assert_eq!(ui.cancel().map(|m| m.0), wanted.take());
                        if matches!(op, Op::Stop) {
                            live = None;
                        }
                    }
                    Op::SourceClosed => live = None,
                    Op::Wait(ms) => std::thread::sleep(Duration::from_millis(ms)),
                    Op::Frame => {
                        if let Some(((id, how), r)) = ui.poll() {
                            prop_assert_eq!(wanted.take(), Some(id));
                            prop_assert!(live.is_none());
                            prop_assert_eq!(r.is_err(), matches!(how, Opener::Fails | Opener::Panics));
                            if let Ok(s) = r {
                                prop_assert_eq!(s.id, id, "a cancelled share went live");
                                live = Some(s);
                            }
                        }
                    }
                }
                prop_assert_eq!(ui.pending(), wanted.is_some());
            }
            // A start never hangs on "Iniciando…", not even when its worker died.
            if ui.pending_mut().is_some_and(|m| m.1 != Opener::Stuck) {
                until("no answer", || ui.poll().is_some());
            }
            // Whatever happened, Stop then Start still works, even with stuck openers around.
            ui.cancel();
            live = None;
            begin(&mut ui, 999, Opener::Quick, &open, &hang);
            until("could not start again", || {
                live = live.take().or(ui.poll().and_then(|(_, r)| r.ok()));
                live.is_some()
            });
            prop_assert_eq!(live.as_ref().unwrap().id, 999);
            // Quit with one more on its way.
            begin(&mut ui, 1000, Opener::Slow(5), &open, &hang);
            drop((ui, live));
            hang.store(false, SeqCst);
            until("something stayed open", || Arc::strong_count(&open) == 1);
            prop_assert_eq!(open.load(SeqCst), 0);
        }
    }

    /// The worker hears about the cancel while it is busy, and one that never got its turn opens
    /// nothing.
    #[test]
    fn a_cancel_reaches_the_worker() {
        let mut ui = Starting::<(), ()>::default();
        let (began_tx, began) = channel();
        let (saw_tx, saw) = channel();
        let busy = move |cancel: Arc<AtomicBool>| {
            began_tx.send(()).unwrap();
            until("never told", || cancel.load(Relaxed));
            saw_tx.send(()).unwrap();
            Ok(())
        };
        ui.begin((), busy, || ());
        began.recv_timeout(LONG).unwrap();
        let turn = ui.turn.clone();
        ui.cancel();
        saw.recv_timeout(LONG).unwrap();

        let busy = turn.lock();
        let (ran_tx, ran) = channel::<()>();
        ui.begin(
            (),
            move |_| ran_tx.send(()).map_err(|e| e.to_string()),
            || (),
        );
        ui.cancel();
        assert!(ran.recv_timeout(LONG).is_err(), "opened after the cancel");
        drop(busy);
    }
}
