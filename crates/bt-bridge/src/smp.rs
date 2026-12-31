//! The peripheral's half of LE pairing, spoken to Android (Core Spec Vol 3, Part H).
//!
//! Android pairs with this bridge, and Windows pairs separately with the real device. The link
//! between Android and the bridge is memory inside this PC, not radio, so the simplest method
//! (LE legacy "Just Works") is enough there. The radio link gets whatever Windows negotiates.

use crate::crypto::{self, Block, CryptoError, PairingAddress};

const PAIRING_REQUEST: u8 = 0x01;
const PAIRING_RESPONSE: u8 = 0x02;
const PAIRING_CONFIRM: u8 = 0x03;
const PAIRING_RANDOM: u8 = 0x04;
const PAIRING_FAILED: u8 = 0x05;
const ENCRYPTION_INFORMATION: u8 = 0x06;
const CENTRAL_IDENTIFICATION: u8 = 0x07;
/// Last of the key messages Android may send; the bridge needs none of them.
const SIGNING_INFORMATION: u8 = 0x0A;
const KEYPRESS_NOTIFICATION: u8 = 0x0E;

pub const REASON_CONFIRM_FAILED: u8 = 0x04;
pub const REASON_KEY_SIZE: u8 = 0x06;
pub const REASON_COMMAND_NOT_SUPPORTED: u8 = 0x07;
pub const REASON_UNSPECIFIED: u8 = 0x08;
pub const REASON_INVALID_PARAMETERS: u8 = 0x0A;

const IO_NO_INPUT_NO_OUTPUT: u8 = 0x03;
const AUTH_BONDING: u8 = 0x01;
const KEY_SIZE: u8 = 16;
const DISTRIBUTE_ENCRYPTION_KEY: u8 = 0x01;
/// "Just Works" uses an all-zero temporary key.
const TEMPORARY_KEY: Block = [0; 16];

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Ignore,
    Reply(Vec<u8>),
    /// Pair the real device now, then report through [`Responder::peripheral_paired`].
    PairPeripheral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMatch {
    /// The key just agreed in this pairing.
    ShortTerm,
    /// A key from an earlier pairing; the caller checks whether that pairing still exists.
    LongTerm,
    Wrong,
}

#[derive(Clone, Copy)]
enum State {
    Idle,
    WaitingForPeripheral {
        request: [u8; 7],
    },
    WaitingForConfirm(Exchange),
    WaitingForRandom {
        exchange: Exchange,
        their_confirm: Block,
        our_random: Block,
    },
    WaitingForEncryption {
        key: Block,
        distribute: bool,
    },
}

#[derive(Clone, Copy)]
struct Exchange {
    request: [u8; 7],
    response: [u8; 7],
}

pub struct Responder {
    initiator: PairingAddress,
    responder: PairingAddress,
    state: State,
}

fn failed(reason: u8) -> Vec<u8> {
    vec![PAIRING_FAILED, reason]
}

fn with_opcode(opcode: u8, value: &[u8]) -> Vec<u8> {
    [&[opcode], value].concat()
}

impl Responder {
    pub fn new(initiator: PairingAddress, responder: PairingAddress) -> Self {
        Self {
            initiator,
            responder,
            state: State::Idle,
        }
    }

    pub fn on_pdu(&mut self, pdu: &[u8]) -> Step {
        let Some((&opcode, body)) = pdu.split_first() else {
            return Step::Ignore;
        };
        match opcode {
            PAIRING_REQUEST => self.on_request(pdu),
            PAIRING_CONFIRM | PAIRING_RANDOM => {
                let Ok(value) = Block::try_from(body) else {
                    return self.fail(REASON_INVALID_PARAMETERS);
                };
                let result = if opcode == PAIRING_CONFIRM {
                    self.on_confirm(value)
                } else {
                    self.on_random(value)
                };
                result.unwrap_or_else(|e| {
                    log::warn!("bt-bridge: pairing stopped: {e}");
                    self.fail(REASON_UNSPECIFIED)
                })
            }
            PAIRING_FAILED => {
                log::info!("bt-bridge: Android stopped pairing (reason {body:02X?})");
                self.state = State::Idle;
                Step::Ignore
            }
            ENCRYPTION_INFORMATION..=SIGNING_INFORMATION | KEYPRESS_NOTIFICATION => Step::Ignore,
            _ => self.fail(REASON_COMMAND_NOT_SUPPORTED),
        }
    }

    fn fail(&mut self, reason: u8) -> Step {
        self.state = State::Idle;
        Step::Reply(failed(reason))
    }

    fn on_request(&mut self, pdu: &[u8]) -> Step {
        let Ok(request) = <[u8; 7]>::try_from(pdu) else {
            return self.fail(REASON_INVALID_PARAMETERS);
        };
        if request[4] < KEY_SIZE {
            return self.fail(REASON_KEY_SIZE);
        }
        self.state = State::WaitingForPeripheral { request };
        Step::PairPeripheral
    }

    pub fn is_waiting_for_peripheral(&self) -> bool {
        matches!(self.state, State::WaitingForPeripheral { .. })
    }

    /// Answers the pairing request once Windows has finished with the real device.
    pub fn peripheral_paired(&mut self, paired: bool) -> Vec<u8> {
        let State::WaitingForPeripheral { request } = self.state else {
            return failed(REASON_UNSPECIFIED);
        };
        if !paired {
            self.state = State::Idle;
            return failed(REASON_UNSPECIFIED);
        }
        let response = [
            PAIRING_RESPONSE,
            IO_NO_INPUT_NO_OUTPUT,
            0, // no out-of-band data
            request[3] & AUTH_BONDING,
            KEY_SIZE,
            0, // Android's own keys are not needed
            request[6] & DISTRIBUTE_ENCRYPTION_KEY,
        ];
        self.state = State::WaitingForConfirm(Exchange { request, response });
        response.to_vec()
    }

    fn confirm(&self, exchange: &Exchange, random: &Block) -> Result<Block, CryptoError> {
        crypto::confirm_value(
            &TEMPORARY_KEY,
            random,
            &exchange.request,
            &exchange.response,
            self.initiator,
            self.responder,
        )
    }

    fn on_confirm(&mut self, their_confirm: Block) -> Result<Step, CryptoError> {
        let State::WaitingForConfirm(exchange) = self.state else {
            return Ok(self.fail(REASON_UNSPECIFIED));
        };
        let our_random = crypto::random()?;
        let our_confirm = self.confirm(&exchange, &our_random)?;
        self.state = State::WaitingForRandom {
            exchange,
            their_confirm,
            our_random,
        };
        Ok(Step::Reply(with_opcode(PAIRING_CONFIRM, &our_confirm)))
    }

    fn on_random(&mut self, their_random: Block) -> Result<Step, CryptoError> {
        let State::WaitingForRandom {
            exchange,
            their_confirm,
            our_random,
        } = self.state
        else {
            return Ok(self.fail(REASON_UNSPECIFIED));
        };
        if self.confirm(&exchange, &their_random)? != their_confirm {
            return Ok(self.fail(REASON_CONFIRM_FAILED));
        }
        self.state = State::WaitingForEncryption {
            key: crypto::short_term_key(&TEMPORARY_KEY, &our_random, &their_random)?,
            distribute: exchange.response[6] & DISTRIBUTE_ENCRYPTION_KEY != 0,
        };
        Ok(Step::Reply(with_opcode(PAIRING_RANDOM, &our_random)))
    }

    /// Classifies the key Android wants to encrypt the link with.
    pub fn check_key(&self, diversifier: u16, random: &[u8; 8], key: &Block) -> KeyMatch {
        let is_short_term = diversifier == 0 && random == &[0; 8];
        match &self.state {
            State::WaitingForEncryption { key: expected, .. }
                if is_short_term && key == expected =>
            {
                KeyMatch::ShortTerm
            }
            State::WaitingForEncryption { .. } => KeyMatch::Wrong,
            _ if is_short_term => KeyMatch::Wrong,
            _ => KeyMatch::LongTerm,
        }
    }

    /// Ends the pairing. Returns the long-term key messages for Android to store, if it asked.
    pub fn finish(&mut self) -> Result<Vec<Vec<u8>>, CryptoError> {
        let State::WaitingForEncryption { distribute, .. } = self.state else {
            return Ok(Vec::new());
        };
        self.state = State::Idle;
        if !distribute {
            return Ok(Vec::new());
        }
        let long_term_key: Block = crypto::random()?;
        let mut identification: [u8; 10] = crypto::random()?;
        // Zero marks a short-term key, so a stored key must never use it.
        identification[0] |= 1;
        Ok(vec![
            with_opcode(ENCRYPTION_INFORMATION, &long_term_key),
            with_opcode(CENTRAL_IDENTIFICATION, &identification),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: [u8; 7] = [0x01, 0x04, 0x00, 0x2D, 0x10, 0x0F, 0x0F];
    const ANDROID: PairingAddress = PairingAddress {
        random: true,
        bytes: [1, 2, 3, 4, 5, 0x46],
    };
    const DEVICE: PairingAddress = PairingAddress {
        random: false,
        bytes: [6, 5, 4, 3, 2, 1],
    };

    fn reply(step: Step) -> Vec<u8> {
        match step {
            Step::Reply(pdu) => pdu,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    fn block(pdu: &[u8]) -> Block {
        pdu[1..].try_into().expect("16-byte value")
    }

    /// Plays Android's side up to the point where the link gets encrypted.
    fn pair_until_encryption(request: [u8; 7]) -> (Responder, Block) {
        let mut responder = Responder::new(ANDROID, DEVICE);
        assert_eq!(responder.on_pdu(&request), Step::PairPeripheral);
        let response: [u8; 7] = responder
            .peripheral_paired(true)
            .try_into()
            .expect("7 bytes");

        let ours = [0x5A; 16];
        let value = |random: &Block| {
            crypto::confirm_value(&TEMPORARY_KEY, random, &request, &response, ANDROID, DEVICE)
                .expect("crypto")
        };
        let their_confirm = block(&reply(
            responder.on_pdu(&with_opcode(PAIRING_CONFIRM, &value(&ours))),
        ));
        let their_random = block(&reply(
            responder.on_pdu(&with_opcode(PAIRING_RANDOM, &ours)),
        ));
        assert_eq!(value(&their_random), their_confirm);
        let key = crypto::short_term_key(&TEMPORARY_KEY, &their_random, &ours).expect("crypto");
        (responder, key)
    }

    #[test]
    fn full_pairing_agrees_on_a_key_and_hands_out_a_bond() {
        let (mut responder, key) = pair_until_encryption(REQUEST);
        assert_eq!(responder.check_key(0, &[0; 8], &key), KeyMatch::ShortTerm);
        let keys = responder.finish().expect("crypto");
        assert_eq!(keys.len(), 2);
        assert_eq!((keys[0][0], keys[0].len()), (0x06, 17));
        assert_eq!((keys[1][0], keys[1].len()), (0x07, 11));
        assert_ne!(&keys[1][1..3], &[0, 0]);
    }

    #[test]
    fn response_asks_only_for_what_android_offered() {
        let mut responder = Responder::new(ANDROID, DEVICE);
        responder.on_pdu(&[0x01, 0x04, 0x00, 0x00, 0x10, 0x0F, 0x02]);
        assert_eq!(
            responder.peripheral_paired(true),
            [0x02, 0x03, 0x00, 0x00, 0x10, 0x00, 0x00]
        );
    }

    #[test]
    fn no_key_is_sent_when_android_did_not_ask() {
        let (mut responder, _) = pair_until_encryption([0x01, 0x04, 0, 1, 16, 0, 0]);
        assert_eq!(responder.finish(), Ok(Vec::new()));
    }

    #[test]
    fn failed_device_pairing_is_reported_to_android() {
        let mut responder = Responder::new(ANDROID, DEVICE);
        responder.on_pdu(&REQUEST);
        assert_eq!(responder.peripheral_paired(false), [0x05, 0x08]);
        assert_eq!(responder.on_pdu(&REQUEST), Step::PairPeripheral);
    }

    #[test]
    fn wrong_confirm_value_is_refused() {
        let mut responder = Responder::new(ANDROID, DEVICE);
        responder.on_pdu(&REQUEST);
        responder.peripheral_paired(true);
        reply(responder.on_pdu(&with_opcode(PAIRING_CONFIRM, &[1; 16])));
        assert_eq!(
            reply(responder.on_pdu(&with_opcode(PAIRING_RANDOM, &[2; 16]))),
            [0x05, REASON_CONFIRM_FAILED]
        );
    }

    #[test]
    fn malformed_or_unexpected_messages_never_panic() {
        let mut responder = Responder::new(ANDROID, DEVICE);
        assert_eq!(responder.on_pdu(&[]), Step::Ignore);
        assert_eq!(reply(responder.on_pdu(&[0x01, 0x04])), [0x05, 0x0A]);
        assert_eq!(reply(responder.on_pdu(&[0x03, 0x00])), [0x05, 0x0A]);
        assert_eq!(
            reply(responder.on_pdu(&with_opcode(PAIRING_RANDOM, &[0; 16]))),
            [0x05, 0x08]
        );
        assert_eq!(reply(responder.on_pdu(&[0x0C])), [0x05, 0x07]);
        assert_eq!(
            reply(responder.on_pdu(&[0x01, 0x04, 0, 1, 7, 0, 1])),
            [0x05, REASON_KEY_SIZE]
        );
        assert_eq!(responder.on_pdu(&[0x05, 0x08]), Step::Ignore);
        assert_eq!(responder.peripheral_paired(true), [0x05, 0x08]);
    }

    #[test]
    fn keys_are_classified() {
        let idle = Responder::new(ANDROID, DEVICE);
        assert_eq!(idle.check_key(7, &[1; 8], &[9; 16]), KeyMatch::LongTerm);
        assert_eq!(idle.check_key(0, &[0; 8], &[9; 16]), KeyMatch::Wrong);
        let (pairing, _) = pair_until_encryption(REQUEST);
        assert_eq!(pairing.check_key(0, &[0; 8], &[9; 16]), KeyMatch::Wrong);
    }
}
