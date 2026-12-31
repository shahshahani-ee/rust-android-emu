//! Runs pairing and encryption for one connection, on its own thread.
//!
//! Pairing the real device can take many seconds, so it runs on a further thread. This one keeps
//! listening, so that Android can cancel or disconnect in the meantime.

use crate::crypto::Block;
use crate::smp::{KeyMatch, Responder, Step};
use crate::winrt_ble::GattBackend;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

/// HCI status codes for the encryption result.
pub const STATUS_OK: u8 = 0x00;
pub const STATUS_KEY_MISSING: u8 = 0x06;

/// A connected device that can be paired.
pub trait Peripheral: GattBackend {
    fn is_paired(&self) -> bool;
    /// Blocks until pairing has finished, or soon after `cancelled` becomes true.
    /// Succeeds at once when already paired.
    fn pair(&self, cancelled: &AtomicBool) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Smp(Vec<u8>),
    StartEncryption {
        diversifier: u16,
        random: [u8; 8],
        key: Block,
    },
    /// The numbered pairing attempt has ended.
    PeripheralPaired {
        attempt: u64,
        paired: bool,
    },
    Closed,
}

/// Where answers to Android go.
pub trait Link: Send {
    fn send_smp(&self, pdu: &[u8]);
    /// `refreshed` is true when the link was already encrypted.
    fn encryption_result(&self, status: u8, refreshed: bool);
}

/// The connection's end of its security thread. Dropping it ends the thread and any pairing.
pub struct Session {
    requests: Sender<Request>,
}

impl Session {
    pub fn start(
        name: String,
        responder: Responder,
        peripheral: Arc<dyn Peripheral>,
        link: impl Link + 'static,
    ) -> std::io::Result<Self> {
        let (requests, receiver) = mpsc::channel();
        let worker = Worker {
            requests: requests.clone(),
            responder,
            peripheral,
            link,
            encrypted: false,
            attempt: 0,
            pairing: None,
        };
        std::thread::Builder::new()
            .name(name)
            .spawn(move || worker.run(&receiver))?;
        Ok(Self { requests })
    }

    pub fn sender(&self) -> Sender<Request> {
        self.requests.clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Closed);
    }
}

struct Worker<L> {
    requests: Sender<Request>,
    responder: Responder,
    peripheral: Arc<dyn Peripheral>,
    link: L,
    encrypted: bool,
    attempt: u64,
    /// Cancels the running pairing attempt.
    pairing: Option<Arc<AtomicBool>>,
}

impl<L: Link> Worker<L> {
    fn run(mut self, requests: &Receiver<Request>) {
        while let Ok(request) = requests.recv() {
            match request {
                Request::Smp(pdu) => self.on_smp(&pdu),
                Request::StartEncryption {
                    diversifier,
                    random,
                    key,
                } => self.on_encryption(diversifier, &random, &key),
                Request::PeripheralPaired { attempt, paired } => {
                    // A cancelled attempt may still report; its answer is no longer wanted.
                    if attempt == self.attempt && self.pairing.take().is_some() {
                        self.link
                            .send_smp(&self.responder.peripheral_paired(paired));
                    }
                }
                Request::Closed => break,
            }
        }
        self.cancel_pairing();
    }

    fn cancel_pairing(&mut self) {
        if let Some(cancelled) = self.pairing.take() {
            cancelled.store(true, Ordering::Release);
        }
    }

    fn on_smp(&mut self, pdu: &[u8]) {
        match self.responder.on_pdu(pdu) {
            Step::Ignore => {}
            Step::Reply(reply) => self.link.send_smp(&reply),
            Step::PairPeripheral => self.start_pairing(),
        }
        if !self.responder.is_waiting_for_peripheral() {
            self.cancel_pairing();
        }
    }

    fn start_pairing(&mut self) {
        // A repeated request is answered by the attempt already running.
        if self.pairing.is_some() {
            return;
        }
        self.attempt += 1;
        let attempt = self.attempt;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.pairing = Some(Arc::clone(&cancelled));
        let peripheral = Arc::clone(&self.peripheral);
        let requests = self.requests.clone();
        std::thread::spawn(move || {
            let result = peripheral.pair(&cancelled);
            match &result {
                Ok(()) => log::info!("bt-bridge: device paired with Windows"),
                Err(e) => log::warn!("bt-bridge: device pairing failed: {e}"),
            }
            let _ = requests.send(Request::PeripheralPaired {
                attempt,
                paired: result.is_ok(),
            });
        });
    }

    fn on_encryption(&mut self, diversifier: u16, random: &[u8; 8], key: &Block) {
        let matched = self.responder.check_key(diversifier, random, key);
        if !is_accepted(matched, &*self.peripheral) {
            self.link
                .encryption_result(STATUS_KEY_MISSING, self.encrypted);
            return;
        }
        self.link.encryption_result(STATUS_OK, self.encrypted);
        self.encrypted = true;
        if matched == KeyMatch::ShortTerm {
            hand_out_bond(&mut self.responder, &self.link);
        }
    }
}

/// Windows holds the lasting record of a pairing. If it is gone, reporting the key as missing
/// makes Android offer to pair again.
fn is_accepted(matched: KeyMatch, peripheral: &dyn Peripheral) -> bool {
    match matched {
        KeyMatch::ShortTerm => true,
        KeyMatch::LongTerm => peripheral.is_paired(),
        KeyMatch::Wrong => false,
    }
}

fn hand_out_bond(responder: &mut Responder, link: &dyn Link) {
    match responder.finish() {
        Ok(keys) => keys.iter().for_each(|pdu| link.send_smp(pdu)),
        Err(e) => log::warn!("bt-bridge: could not create a bond: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::PairingAddress;
    use crate::simulated::SimulatedPeripheral;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);
    const PAIRING_REQUEST: [u8; 7] = [1, 4, 0, 1, 16, 0, 1];
    const ADDRESS: PairingAddress = PairingAddress {
        random: false,
        bytes: [1; 6],
    };

    #[derive(Debug, PartialEq, Eq)]
    enum Sent {
        Smp(Vec<u8>),
        Encryption(u8, bool),
    }

    impl Link for Sender<Sent> {
        fn send_smp(&self, pdu: &[u8]) {
            let _ = self.send(Sent::Smp(pdu.to_vec()));
        }
        fn encryption_result(&self, status: u8, refreshed: bool) {
            let _ = self.send(Sent::Encryption(status, refreshed));
        }
    }

    /// Pairing that only ends when it is cancelled.
    struct NeverPairs {
        ended: Sender<()>,
    }

    impl GattBackend for NeverPairs {
        fn read_char(&self, _: usize) -> Result<Vec<u8>, u8> {
            Err(0x0E)
        }
        fn write_char(&self, _: usize, _: &[u8], _: bool) -> Result<(), u8> {
            Err(0x0E)
        }
        fn set_cccd(
            &self,
            _: usize,
            _: u16,
            _: u16,
            _: Arc<dyn Fn(u16, Vec<u8>) + Send + Sync>,
        ) -> Result<(), u8> {
            Err(0x0E)
        }
    }

    impl Peripheral for NeverPairs {
        fn is_paired(&self) -> bool {
            false
        }
        fn pair(&self, cancelled: &AtomicBool) -> Result<(), String> {
            let deadline = Instant::now() + WAIT;
            while !cancelled.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "pairing was never cancelled");
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = self.ended.send(());
            Err("cancelled".to_string())
        }
    }

    fn start(peripheral: Arc<dyn Peripheral>) -> (Session, Receiver<Sent>) {
        let (tx, rx) = mpsc::channel();
        let responder = Responder::new(ADDRESS, ADDRESS);
        let session = Session::start("test".into(), responder, peripheral, tx).expect("thread");
        (session, rx)
    }

    fn simulated(paired: bool) -> (Arc<AtomicBool>, Arc<dyn Peripheral>) {
        let bond = Arc::new(AtomicBool::new(paired));
        let device = Arc::new(SimulatedPeripheral::new(Arc::clone(&bond)));
        (bond, device)
    }

    fn ask(session: &Session, request: Request) {
        session.sender().send(request).expect("thread is alive");
    }

    fn key_request(diversifier: u16, random: [u8; 8]) -> Request {
        Request::StartEncryption {
            diversifier,
            random,
            key: [2; 16],
        }
    }

    #[test]
    fn pairing_request_pairs_the_real_device_before_answering() {
        let (bond, device) = simulated(false);
        let (session, sent) = start(device);
        ask(&session, Request::Smp(PAIRING_REQUEST.to_vec()));
        let answer = sent.recv_timeout(WAIT).expect("answer");
        assert!(matches!(answer, Sent::Smp(pdu) if pdu[0] == 0x02));
        assert!(bond.load(Ordering::Acquire));
    }

    #[test]
    fn stored_key_works_only_while_windows_is_paired() {
        let (bond, device) = simulated(true);
        let (session, sent) = start(device);
        let try_key = || {
            ask(&session, key_request(5, [1; 8]));
            sent.recv_timeout(WAIT).expect("answer")
        };
        assert_eq!(try_key(), Sent::Encryption(STATUS_OK, false));
        assert_eq!(try_key(), Sent::Encryption(STATUS_OK, true));
        bond.store(false, Ordering::Release);
        assert_eq!(try_key(), Sent::Encryption(STATUS_KEY_MISSING, true));
    }

    #[test]
    fn unknown_short_term_key_is_refused() {
        let (_, device) = simulated(true);
        let (session, sent) = start(device);
        ask(&session, key_request(0, [0; 8]));
        assert_eq!(
            sent.recv_timeout(WAIT),
            Ok(Sent::Encryption(STATUS_KEY_MISSING, false))
        );
    }

    #[test]
    fn android_can_cancel_and_nothing_is_answered() {
        let (ended_tx, ended) = mpsc::channel();
        let (session, sent) = start(Arc::new(NeverPairs { ended: ended_tx }));
        ask(&session, Request::Smp(PAIRING_REQUEST.to_vec()));
        ask(&session, Request::Smp(vec![0x05, 0x08]));
        ended.recv_timeout(WAIT).expect("pairing was cancelled");
        assert!(sent.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn closing_the_connection_cancels_pairing() {
        let (ended_tx, ended) = mpsc::channel();
        let (session, sent) = start(Arc::new(NeverPairs { ended: ended_tx }));
        ask(&session, Request::Smp(PAIRING_REQUEST.to_vec()));
        drop(session);
        ended.recv_timeout(WAIT).expect("pairing was cancelled");
        assert_eq!(
            sent.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
