//! A device's Board request, signed by the device (Board #235). The Board's
//! machine lets the app's owner-only changes through without a Confirm
//! (`confirm.rs`). When the app asks through a machine that does not keep the
//! Board, only this signature says so: a machine's own word does not, since
//! an agent there can say the same. The signature names the machine that the
//! device asked, so no other machine can pass it on, and counts once
//! (`Board::first_use`), for `SIGNED_FOR`.
use anyhow::Context;
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::board::{Ask, Board};
use crate::confirm::owner;
use crate::network::{Kind, Network};

/// How far a request's time may be from the Board's clock, in seconds.
pub const SIGNED_FOR: u64 = 120;

/// First in the signed bytes: the device's key also signs for iroh.
const CONTEXT: &str = "etd: a device's Board request";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedAsk {
    /// The `Ask` as JSON, byte for byte what the device signed: a machine
    /// between, with an older etd, cannot change it by reading it.
    pub ask: String,
    pub device: EndpointId,
    /// Unix seconds, by the device's clock.
    pub at: u64,
    pub nonce: u64,
    pub signature: Signature,
}

fn signing_bytes(ask: &str, through: &EndpointId, at: u64, nonce: u64) -> anyhow::Result<Vec<u8>> {
    Ok(postcard::to_stdvec(&(CONTEXT, through, at, nonce, ask))?)
}

/// The Board request `json` (an `Ask`) with the signature of the device that
/// has `key`, for a stream to machine `through`: `Routed` as JSON.
pub fn sign(json: &str, key: &SecretKey, through: &EndpointId, now: u64) -> anyhow::Result<String> {
    let mut routed: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json).context("not a Board request")?;
    let mut nonce = [0; 8];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("no random numbers: {e}"))?;
    let nonce = u64::from_le_bytes(nonce);
    let signature = key.sign(&signing_bytes(json, through, now, nonce)?);
    let signed = SignedAsk { ask: json.to_string(), device: key.public(), at: now, nonce, signature };
    routed.insert("signed".into(), serde_json::to_value(signed)?);
    Ok(serde_json::to_string(&routed)?)
}

impl SignedAsk {
    /// What the device asked, as the owner. An error if this did not come
    /// from a device of `network` that may reach `me` (the Board's machine),
    /// through machine `through` (the connection's), just now. The caller
    /// also checks `Board::first_use`.
    pub fn open(&self, network: &Network, me: &EndpointId, through: &EndpointId, now: u64) -> Result<Ask, String> {
        let is_device = network.member(&self.device).is_some_and(|m| m.kind == Kind::Device);
        if !is_device || !network.may_reach(&self.device, me) {
            return Err("this request is not signed by a device of the owner".into());
        }
        let bytes = signing_bytes(&self.ask, through, self.at, self.nonce).map_err(|e| format!("{e:#}"))?;
        if self.device.verify(&bytes, &self.signature).is_err() {
            return Err("the device's signature on this request is not valid".into());
        }
        let off = now.abs_diff(self.at);
        if off > SIGNED_FOR {
            return Err(format!("the device signed this request {off} s from now (at most {SIGNED_FOR}): check its clock, then try again"));
        }
        let ask: Ask = serde_json::from_str(&self.ask).map_err(|e| format!("not a Board request: {e}"))?;
        // A device is the owner, whatever it says.
        Ok(Ask { by: owner(), ..ask })
    }
}

impl Board {
    /// False: this signed request was here before (a copy, sent again).
    /// Saved with the Board, so a restart does not forget it.
    pub fn first_use(&mut self, signed: &SignedAsk, now: u64) -> bool {
        self.signed.retain(|(_, at)| now.saturating_sub(*at) <= SIGNED_FOR);
        if self.signed.iter().any(|(nonce, _)| *nonce == signed.nonce) {
            return false;
        }
        self.signed.push((signed.nonce, signed.at));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Caller, Op};
    use crate::confirm::Routed;
    use crate::network::State;

    const NOW: u64 = 1_000_000;

    fn key(seed: u8) -> SecretKey {
        SecretKey::from_bytes(&[seed; 32])
    }

    /// hub (1), laptop (2), phone (3), a relative's managed phone (4).
    fn network() -> Network {
        let (hub, id) = (key(1).public(), |n| key(n).public());
        let mut net = Network::new(&key(9), "home", hub, "hub");
        net.set(id(2), State::member("laptop".into(), Kind::Machine, vec![]), hub);
        net.set(id(3), State::member("phone".into(), Kind::Device, vec![]), hub);
        net.set(id(4), State::Managed { name: "mum".into(), kind: Kind::Device, relays: vec![] }, hub);
        net
    }

    fn confirm() -> String {
        serde_json::to_string(&Ask { by: owner(), op: Op::Confirm { id: 1, yes: true, what: None, text: None } }).unwrap()
    }

    /// Signed by `by` for the laptop, as the Board's machine reads it.
    fn signed(by: u8, json: &str) -> SignedAsk {
        let json = sign(json, &key(by), &key(2).public(), NOW).unwrap();
        serde_json::from_str::<Routed>(&json).unwrap().signed.unwrap()
    }

    fn open(signed: &SignedAsk, through: u8, now: u64) -> Result<Ask, String> {
        signed.open(&network(), &key(1).public(), &key(through).public(), now)
    }

    #[test]
    fn a_devices_signature_makes_it_the_owner() {
        let ask = open(&signed(3, &confirm()), 2, NOW + 5).unwrap();
        assert_eq!(ask, Ask { by: owner(), op: Op::Confirm { id: 1, yes: true, what: None, text: None } });
        // Whatever it says, as on its own connection.
        let by = Caller::Agent { session: "x".into(), claude_session: String::new(), project: String::new(), cwd: String::new() };
        let agent = serde_json::to_string(&Ask { by, op: Op::Overview }).unwrap();
        assert_eq!(open(&signed(3, &agent), 2, NOW).unwrap().by, owner());
        // A machine that does not know `signed` still reads the request.
        let json = sign(&confirm(), &key(3), &key(2).public(), NOW).unwrap();
        assert_eq!(serde_json::from_str::<Ask>(&json).unwrap().op, Op::Confirm { id: 1, yes: true, what: None, text: None });
    }

    #[test]
    fn nobody_elses_signature_does() {
        for (by, who) in [(2, "a machine"), (4, "a managed device"), (7, "a stranger")] {
            let error = open(&signed(by, &confirm()), 2, NOW).unwrap_err();
            assert!(error.contains("not signed by a device"), "{who}: {error}");
        }
        // A revoked phone.
        let mut net = network();
        net.set(key(3).public(), State::Removed, key(1).public());
        assert!(signed(3, &confirm()).open(&net, &key(1).public(), &key(2).public(), NOW).is_err());
    }

    #[test]
    fn a_changed_or_moved_or_old_one_is_refused() {
        let good = signed(3, &confirm());
        let bad = [
            SignedAsk { ask: good.ask.replace(r#""id":1"#, r#""id":2"#), ..good.clone() },
            SignedAsk { nonce: good.nonce.wrapping_add(1), ..good.clone() },
            SignedAsk { at: good.at + 1, ..good.clone() },
            // A machine's own signature, under the phone's name.
            SignedAsk { device: key(3).public(), ..signed(2, &confirm()) },
        ];
        for changed in &bad {
            let error = open(changed, 2, NOW).unwrap_err();
            assert!(error.contains("not valid"), "{error}");
        }
        assert!(open(&good, 5, NOW).unwrap_err().contains("not valid"), "sent on by a machine that the phone did not ask");
        assert!(open(&good, 2, NOW + SIGNED_FOR).is_ok() && open(&good, 2, NOW - SIGNED_FOR).is_ok());
        for now in [NOW + SIGNED_FOR + 1, NOW - SIGNED_FOR - 1] {
            assert!(open(&good, 2, now).unwrap_err().contains("check its clock"));
        }
    }

    #[test]
    fn counts_once_for_as_long_as_it_is_valid() {
        let (one, two) = (signed(3, &confirm()), signed(3, &confirm()));
        let mut board = Board::default();
        assert!(board.first_use(&one, NOW));
        assert!(board.first_use(&two, NOW), "the same request, asked again by the owner");
        // Also after a restart, until `open` refuses it for its age.
        let mut board: Board = serde_json::from_str(&serde_json::to_string(&board).unwrap()).unwrap();
        assert!(!board.first_use(&one, NOW + SIGNED_FOR));
        assert!(open(&one, 2, NOW + SIGNED_FOR + 1).is_err());
        board.first_use(&signed(3, &confirm()), NOW + SIGNED_FOR + 1);
        assert_eq!(board.signed.len(), 1, "the old ones are forgotten");
    }
}
