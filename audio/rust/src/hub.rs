//! The subscriber hub: `mic_server`'s one [`AudioCapture`] and the subscribers attached
//! to it.
//!
//! The device opens with the first subscriber and closes with the last: opening at
//! startup would hold the microphone while nobody listens, and the VAD needs a continuous
//! stream while anyone does. A subscriber is attached exactly while a device is open, so
//! a device is recorded only once it opened and a failed switch reopens the one it left.
//!
//! Each subscriber gets a clone of each event: a segment, an utterance or a piece of a long
//! one as the socket carries it, is about 300 KB and there are one or two subscribers, an
//! application and an MCP `listen` window, so a copy costs less than sharing. One that
//! stopped reading is skipped with a warning, because blocking the pump would stall the
//! microphone for everybody.
//!
//! The state is behind a `std::sync::Mutex`: nothing awaits while holding it, and a
//! synchronous lock lets [`Subscription`]'s `Drop` detach, so a session that ends by
//! disconnect, error or a dropped future releases the microphone like `unsubscribe`.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::capture::AudioCapture;
use crate::config::AudioConfig;
use crate::event::VadEvent;
use crate::mic::{MicError, list_input_devices};

/// Per-subscriber channel depth. Small, because these carry utterances, not frames, and a
/// subscriber that is more than a few utterances behind is not going to catch up.
const SUB_CHANNEL_CAP: usize = 8;

/// What a subscriber's channel carries: the capture's events, to every subscriber, and
/// the answer to [`Hub::ask_so_far`], to the subscribers that asked.
#[derive(Debug, Clone, PartialEq)]
pub enum Delivery {
    Event(VadEvent),
    /// The utterance in progress when the VAD thread answered, empty when there was none.
    SoFar(Vec<i16>),
}

/// The VAD thread's answer to one ask, on its way to the pump.
type Answer = oneshot::Receiver<Vec<i16>>;

struct Sub {
    id: u64,
    peer: String,
    since: Instant,
    tx: mpsc::Sender<Delivery>,
    /// Waiting for the answer to its ask; cleared when the pump hands it over.
    asked: bool,
}

struct HubState {
    capture: AudioCapture,
    /// The device to open, by cpal's name. `None` = the system default.
    device: Option<String>,
    subs: Vec<Sub>,
    next_id: u64,
    /// Forwards the capture's events to the subscribers. Lives exactly as long as the
    /// open device does.
    pump: Option<tokio::task::JoinHandle<()>>,
    /// Hands the pump the answers it waits for, so each reaches the subscribers after
    /// every event sent before it. Replaced with the pump.
    answers: Option<mpsc::UnboundedSender<Answer>>,
}

/// One process's microphone: the capture, the subscribers, and the rule that ties them.
pub struct Hub {
    /// The framing every subscriber is told about in `ready` and every segment obeys.
    pub config: AudioConfig,
    state: Mutex<HubState>,
}

/// A subscriber's registration. Detaching is `Drop`, so a session that ends any way at
/// all releases its claim on the microphone.
pub struct Subscription {
    hub: Arc<Hub>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.detach(self.id);
    }
}

impl Subscription {
    /// The registration's id, as it appears in the attach/detach log lines.
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Hub {
    pub fn new(config: AudioConfig, device: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            config,
            state: Mutex::new(HubState {
                capture: AudioCapture::new(config),
                device,
                subs: Vec::new(),
                next_id: 1,
                pump: None,
                answers: None,
            }),
        })
    }

    /// Start the pump over a capture's events, replacing any earlier one's answer channel.
    fn start_pump(self: &Arc<Self>, st: &mut HubState, events: mpsc::Receiver<VadEvent>) {
        // An ask the replaced pump never answered: the utterance it asked about was on
        // the VAD thread that closed with the old device.
        hand_over(st, Vec::new());
        let (answers, answered) = mpsc::unbounded_channel();
        st.answers = Some(answers);
        st.pump = Some(tokio::spawn(pump(self.clone(), events, answered)));
    }

    /// Attach a subscriber, opening the device if this is the first one.
    ///
    /// `device` is honoured only when nothing is open yet, so a later subscriber cannot
    /// move the microphone under an earlier one. A request that comes too late is logged,
    /// since the client cannot otherwise see that its device was not used. A requested
    /// device that fails to open is not recorded, so the next subscriber does not try it.
    pub fn subscribe(
        self: &Arc<Self>,
        peer: &str,
        device: Option<&str>,
    ) -> Result<(Subscription, mpsc::Receiver<Delivery>), MicError> {
        let (tx, rx) = mpsc::channel(SUB_CHANNEL_CAP);
        let mut st = self.state.lock().expect("hub state");

        if st.subs.is_empty() {
            let requested = device.map(str::to_string).or_else(|| st.device.clone());
            let events = st.capture.start(requested.as_deref())?;
            st.device = requested;
            self.start_pump(&mut st, events);
        } else if let Some(d) = device
            && st.device.as_deref() != Some(d)
        {
            warn!(
                "[Hub] {} asked for device {:?} but the microphone is already open on {:?} \
                 — one device, first subscriber wins",
                peer, d, st.device.as_deref().unwrap_or("default"),
            );
        }

        let id = st.next_id;
        st.next_id += 1;
        st.subs.push(Sub { id, peer: peer.to_string(), since: Instant::now(), tx, asked: false });
        info!(
            "[Hub] {} attached (#{}) — {} subscriber(s), device {:?}",
            peer, id, st.subs.len(), st.device.as_deref().unwrap_or("default"),
        );

        Ok((Subscription { hub: self.clone(), id }, rx))
    }

    /// Detach a subscriber, closing the device if it was the last one.
    fn detach(&self, id: u64) {
        let mut st = self.state.lock().expect("hub state");
        let Some(pos) = st.subs.iter().position(|s| s.id == id) else { return };
        let sub = st.subs.remove(pos);
        info!(
            "[Hub] {} detached (#{}) after {:.1}s — {} subscriber(s) left",
            sub.peer, sub.id, sub.since.elapsed().as_secs_f64(), st.subs.len(),
        );
        if st.subs.is_empty() {
            close_device(&mut st);
        }
    }

    /// Hand one event to every attached subscriber; the pump calls it. A subscriber whose
    /// receiver is gone is removed here, since its session has already ended.
    fn deliver(&self, event: VadEvent) {
        let mut st = self.state.lock().expect("hub state");
        st.subs.retain(|s| offer(s, Delivery::Event(event.clone())));
    }

    /// Ask for the utterance in progress on behalf of subscriber `id`. The answer reaches
    /// that subscriber's channel as [`Delivery::SoFar`], after every event the VAD thread
    /// sent before it; one VAD answer serves every subscriber asking at the time. With no
    /// device open, nothing is being recorded and the answer is empty at once.
    pub fn ask_so_far(&self, id: u64) {
        let mut st = self.state.lock().expect("hub state");
        let Some(sub) = st.subs.iter_mut().find(|s| s.id == id) else { return };
        sub.asked = true;
        let asked = match (st.capture.ask_so_far(), &st.answers) {
            (Some(answer), Some(answers)) => answers.send(answer).map_err(|_| ()),
            _ => Err(()),
        };
        if asked.is_err() {
            hand_over(&mut st, Vec::new());
        }
    }

    /// The pump's half of [`Hub::ask_so_far`]: hand `so_far` to every subscriber that
    /// asked, and to nobody else.
    fn answer(&self, so_far: Vec<i16>) {
        hand_over(&mut self.state.lock().expect("hub state"), so_far);
    }

    /// The input devices this machine offers, and which is the system default.
    pub fn devices(&self) -> Vec<(String, bool)> {
        list_input_devices()
    }

    /// Move the microphone to another device under whoever is attached; the change
    /// applies to every subscriber. With nobody attached it only records the choice for
    /// the next subscriber to open.
    ///
    /// Opening the new device closes the old one first (`AudioCapture::start`), so a
    /// device that fails to open is answered with its error and the device the hub had
    /// is opened again. Where that fails too, every subscriber is detached, since none
    /// has a device left to hear.
    pub fn set_device(self: &Arc<Self>, device: Option<&str>) -> Result<(), MicError> {
        let mut st = self.state.lock().expect("hub state");
        if st.subs.is_empty() {
            st.device = device.map(str::to_string);
            info!("[Hub] device set to {:?} — opens with the next subscriber",
                  st.device.as_deref().unwrap_or("default"));
            return Ok(());
        }
        if let Some(h) = st.pump.take() {
            h.abort();
        }
        let refused = match st.capture.start(device) {
            Ok(events) => {
                st.device = device.map(str::to_string);
                self.start_pump(&mut st, events);
                info!("[Hub] device switched to {:?} for {} subscriber(s)",
                      st.device.as_deref().unwrap_or("default"), st.subs.len());
                return Ok(());
            }
            Err(e) => e,
        };
        let had = st.device.clone();
        match st.capture.start(had.as_deref()) {
            Ok(events) => {
                self.start_pump(&mut st, events);
                warn!("[Hub] cannot open {:?} ({}) — back on {:?} for {} subscriber(s)",
                      device.unwrap_or("default"), refused,
                      had.as_deref().unwrap_or("default"), st.subs.len());
            }
            Err(e) => {
                warn!("[Hub] cannot open {:?} ({}) nor reopen {:?} ({}) — {} subscriber(s) \
                       detached",
                      device.unwrap_or("default"), refused,
                      had.as_deref().unwrap_or("default"), e, st.subs.len());
                st.subs.clear();
            }
        }
        Err(refused)
    }

    /// The device currently open (or chosen), `None` for the system default.
    pub fn current_device(&self) -> Option<String> {
        self.state.lock().expect("hub state").device.clone()
    }

    /// How many subscribers are attached.
    pub fn subscriber_count(&self) -> usize {
        self.state.lock().expect("hub state").subs.len()
    }

    /// Close the device regardless of who is attached. The shutdown path: the process is
    /// going away, and the microphone should be free before it does.
    pub fn shutdown(&self) {
        let mut st = self.state.lock().expect("hub state");
        st.subs.clear();
        close_device(&mut st);
    }
}

fn close_device(st: &mut HubState) {
    if let Some(h) = st.pump.take() {
        h.abort();
    }
    st.answers = None;
    if st.capture.is_active() {
        st.capture.stop();
        info!("[Hub] no subscribers left — microphone released");
    }
}

/// Try one delivery to one subscriber, and whether to keep it: a full channel loses the
/// delivery and keeps the subscriber, a closed one is a session that has ended.
fn offer(s: &Sub, d: Delivery) -> bool {
    match s.tx.try_send(d) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!("[Hub] {} is {} events behind — dropping this one for it",
                  s.peer, SUB_CHANNEL_CAP);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Hand an answer to the subscribers that asked and clear their marks. An answer nobody
/// is waiting for, the second of two asks one answer already served, goes nowhere.
fn hand_over(st: &mut HubState, so_far: Vec<i16>) {
    st.subs.retain_mut(|s| {
        if !s.asked {
            return true;
        }
        s.asked = false;
        offer(s, Delivery::SoFar(so_far.clone()))
    });
}

/// Forwards the capture's events to the subscribers until the capture stops, and each
/// answer the VAD thread gives after every event it sent before that answer.
async fn pump(
    hub: Arc<Hub>,
    mut events: mpsc::Receiver<VadEvent>,
    mut answers: mpsc::UnboundedReceiver<Answer>,
) {
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(ev) => hub.deliver(ev),
                None => return,
            },
            Some(answer) = answers.recv() => {
                // One VAD frame at most: the loop answers at the top of every iteration.
                // A thread that ended dropped the reply, and nothing is being recorded.
                let so_far = answer.await.unwrap_or_default();
                // The VAD thread sent these before it answered, so they go first.
                while let Ok(ev) = events.try_recv() {
                    hub.deliver(ev);
                }
                hub.answer(so_far);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Hub {
        /// Whether an input stream is open.
        fn is_open(&self) -> bool {
            self.state.lock().expect("hub state").capture.is_active()
        }
    }

    fn hub() -> Arc<Hub> {
        Hub::new(AudioConfig::default(), None)
    }

    /// A subscriber registered by hand, so no device opens.
    fn sub(id: u64, peer: &str, tx: mpsc::Sender<Delivery>) -> Sub {
        Sub { id, peer: peer.into(), since: Instant::now(), tx, asked: false }
    }

    /// A server nobody listens through holds no microphone, so `mic_server` can run
    /// beside every other application that wants a device.
    #[test]
    fn a_hub_with_no_subscribers_holds_no_device() {
        let h = hub();
        assert!(!h.is_open());
        assert_eq!(h.subscriber_count(), 0);
    }

    /// A device that cannot be opened must leave nothing behind: no phantom subscriber
    /// that would make the next `subscribe` believe the device is already up.
    #[tokio::test]
    async fn a_failed_open_registers_no_subscriber() {
        let h = hub();
        match h.subscribe("test", Some("::no such input device::")) {
            Err(MicError::NoInputDevice) => {}
            Err(other) => panic!("expected NoInputDevice, got {:?}", other),
            Ok(_) => panic!("a device that cannot exist must not open"),
        }
        assert_eq!(h.subscriber_count(), 0);
        assert!(!h.is_open());
        assert_eq!(h.current_device(), None, "a device that did not open is not recorded");
    }

    /// A switch that cannot open its device keeps the one the hub had, and a subscriber
    /// stays attached only while a device is open: here the first name cannot reopen
    /// either, so the subscriber is detached rather than left on a closed device. No
    /// device opens, since neither name exists.
    #[tokio::test]
    async fn a_failed_switch_keeps_the_device_it_had() {
        let h = Hub::new(AudioConfig::default(), Some("::first missing device::".into()));
        let (tx, rx) = mpsc::channel(4);
        {
            let mut st = h.state.lock().unwrap();
            st.subs.push(sub(1, "one", tx));
        }
        match h.set_device(Some("::second missing device::")) {
            Err(MicError::NoInputDevice) => {}
            Err(other) => panic!("expected NoInputDevice, got {:?}", other),
            Ok(()) => panic!("a device that cannot exist must not open"),
        }
        assert_eq!(h.current_device().as_deref(), Some("::first missing device::"));
        assert_eq!(h.subscriber_count(), 0);
        assert!(rx.is_closed(), "a detached subscriber's channel ends");
        assert!(!h.is_open());
    }

    /// The fan-out, with no device: every attached subscriber gets the same utterance.
    #[tokio::test]
    async fn every_subscriber_receives_the_same_segment() {
        let h = hub();
        let (tx1, mut rx1) = mpsc::channel(4);
        let (tx2, mut rx2) = mpsc::channel(4);
        {
            let mut st = h.state.lock().unwrap();
            st.subs.push(sub(1, "a", tx1));
            st.subs.push(sub(2, "b", tx2));
        }

        h.deliver(VadEvent::SpeechStart);
        h.deliver(VadEvent::SpeechEnd { samples: vec![1, 2, 3] });

        for rx in [&mut rx1, &mut rx2] {
            assert_eq!(rx.recv().await, Some(Delivery::Event(VadEvent::SpeechStart)));
            assert_eq!(rx.recv().await,
                       Some(Delivery::Event(VadEvent::SpeechEnd { samples: vec![1, 2, 3] })));
        }
    }

    /// The pump over channels, with no device: a segment the VAD thread sent before its
    /// answer reaches the asker before the answer, even when the pump took the ask first;
    /// the answer reaches the asker alone, once; events reach both subscribers.
    #[tokio::test]
    async fn an_answer_reaches_the_asker_alone_after_the_events_sent_before_it() {
        let h = hub();
        let (tx1, mut asker) = mpsc::channel(4);
        let (tx2, mut other) = mpsc::channel(4);
        {
            let mut st = h.state.lock().unwrap();
            st.subs.push(Sub { asked: true, ..sub(1, "asker", tx1) });
            st.subs.push(sub(2, "other", tx2));
        }
        let (events_tx, events) = mpsc::channel(4);
        let (answers_tx, answers) = mpsc::unbounded_channel();
        let pump = tokio::spawn(pump(h.clone(), events, answers));

        // The pump takes the ask and waits on the VAD thread's answer; the segment the
        // thread sends meanwhile is still the earlier of the two.
        let (reply, answer) = oneshot::channel();
        answers_tx.send(answer).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        events_tx.send(VadEvent::SpeechEnd { samples: vec![1, 2] }).await.unwrap();
        reply.send(vec![5, 6, 7]).unwrap();

        let ended = Delivery::Event(VadEvent::SpeechEnd { samples: vec![1, 2] });
        assert_eq!(asker.recv().await, Some(ended.clone()), "the segment first");
        assert_eq!(asker.recv().await, Some(Delivery::SoFar(vec![5, 6, 7])));
        assert_eq!(other.recv().await, Some(ended));

        // A second answer finds nobody asking, and an event after it reaches both.
        let (reply, answer) = oneshot::channel();
        answers_tx.send(answer).unwrap();
        reply.send(vec![9]).unwrap();
        events_tx.send(VadEvent::SpeechStart).await.unwrap();
        for rx in [&mut asker, &mut other] {
            assert_eq!(rx.recv().await, Some(Delivery::Event(VadEvent::SpeechStart)),
                       "an answer goes to the subscribers that asked, once");
        }
        pump.abort();
    }

    /// With no device open nothing is being recorded: the asker gets an empty answer at
    /// once, and the other subscriber nothing.
    #[tokio::test]
    async fn an_ask_with_no_device_open_answers_empty() {
        let h = hub();
        let (tx1, mut asker) = mpsc::channel(4);
        let (tx2, mut other) = mpsc::channel(4);
        {
            let mut st = h.state.lock().unwrap();
            st.subs.push(sub(1, "asker", tx1));
            st.subs.push(sub(2, "other", tx2));
        }
        h.ask_so_far(1);
        assert_eq!(asker.try_recv().ok(), Some(Delivery::SoFar(Vec::new())));
        assert!(other.try_recv().is_err());
        assert!(!h.state.lock().unwrap().subs[0].asked, "the mark is cleared");
    }

    /// A closed receiver is removed on the next event. A slow one is kept and loses the
    /// event, since dropping a subscriber is worse than dropping an utterance.
    #[tokio::test]
    async fn a_closed_receiver_is_forgotten_and_a_slow_one_is_not() {
        let h = hub();
        let (gone_tx, gone_rx) = mpsc::channel(4);
        let (slow_tx, _slow_rx) = mpsc::channel(1);
        {
            let mut st = h.state.lock().unwrap();
            st.subs.push(sub(1, "gone", gone_tx));
            st.subs.push(sub(2, "slow", slow_tx));
        }
        drop(gone_rx);

        // Two events: the first fills the slow subscriber's one-deep channel, the second
        // finds it full.
        h.deliver(VadEvent::SpeechStart);
        h.deliver(VadEvent::SpeechStart);

        let st = h.state.lock().unwrap();
        assert_eq!(st.subs.len(), 1, "the closed receiver must be dropped");
        assert_eq!(st.subs[0].peer, "slow", "a slow subscriber is not a gone one");
    }

    /// Detaching the last subscriber releases the microphone. No device opens in a test,
    /// so this checks the subscriber list and `is_open`, which a real detach goes through
    /// the same way.
    #[tokio::test]
    async fn detaching_the_last_subscriber_closes_the_device() {
        let h = hub();
        let (tx, _rx) = mpsc::channel(4);
        {
            let mut st = h.state.lock().unwrap();
            st.subs.push(sub(7, "one", tx));
        }
        assert_eq!(h.subscriber_count(), 1);
        h.detach(7);
        assert_eq!(h.subscriber_count(), 0);
        assert!(!h.is_open());
        // A second detach of the same id is a no-op: a session that unsubscribed and then
        // dropped its Subscription arrives here twice.
        h.detach(7);
    }

    /// With nobody attached, choosing a device is a note for later — it must not open
    /// one. A settings screen asks for this while nothing is listening.
    #[tokio::test]
    async fn setting_a_device_with_nobody_attached_opens_nothing() {
        let h = hub();
        h.set_device(Some("Headset")).expect("recording a choice cannot fail");
        assert_eq!(h.current_device().as_deref(), Some("Headset"));
        assert!(!h.is_open());
        h.set_device(None).unwrap();
        assert_eq!(h.current_device(), None);
    }
}
