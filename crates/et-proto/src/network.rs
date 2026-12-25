//! The network: who belongs, signed by the network key (after rayfish's
//! `GroupBlob`). Machines hold the network key's secret half; devices do not,
//! so only machines can change the document.
//!
//! Each member id has one record. Changing a record gives it a stamp one
//! higher than any in the document; merging keeps the record with the higher
//! stamp (counter, then author). So two machines that change the document at
//! the same time both keep their changes, without clocks. A removal is a
//! record too, so it travels like any other change.
//!
//! A member can be managed (after rayfish's managed machines): a managed
//! machine runs etd and the others reach it, but it holds no network key and
//! reaches only managed members. For a relative's Mac you help with.
use std::collections::BTreeMap;

use anyhow::{bail, Context};
use iroh::{EndpointAddr, EndpointId, PublicKey, RelayUrl, SecretKey, Signature};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Runs etd; holds the network key; may revoke.
    Machine,
    /// A phone or tablet; may invite, may not revoke.
    Device,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum State {
    Member {
        name: String,
        kind: Kind,
    },
    Removed,
    /// A member and the relays it is reached on (since 0.0.26): a machine
    /// with its own relays (`ETD_RELAYS`) writes its record this way, so
    /// the others dial it without an address lookup. A machine on n0's
    /// relays keeps `Member`.
    MemberAt {
        name: String,
        kind: Kind,
        relays: Vec<RelayUrl>,
    },
    /// A managed member (since 0.0.38, `etd manage`): a machine that holds
    /// no network key, or a device on one. It reaches only managed members;
    /// every other member reaches it. The last variant: a document without
    /// one decodes on older peers, one with it does not, so every etd and
    /// app must be new before a member is made managed.
    Managed {
        name: String,
        kind: Kind,
        relays: Vec<RelayUrl>,
    },
}

impl State {
    /// A member record, with `relays` (`Member` when there are none).
    pub fn member(name: String, kind: Kind, relays: Vec<RelayUrl>) -> Self {
        if relays.is_empty() {
            Self::Member { name, kind }
        } else {
            Self::MemberAt { name, kind, relays }
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    pub counter: u64,
    pub author: EndpointId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Record {
    pub state: State,
    pub stamp: Stamp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Network {
    /// The network key's public half. Also the network's id.
    pub key: PublicKey,
    pub name: String,
    pub records: BTreeMap<EndpointId, Record>,
}

/// A network document and the network key's signature over it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Signed {
    pub network: Network,
    pub signature: Signature,
}

/// One key change, after a machine was revoked: `old` (the document with
/// that machine removed, signed by the old key) and `new` (the same document
/// with the new key, signed by it).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rotation {
    pub old: Signed,
    pub new: Signed,
}

impl Rotation {
    /// Both signed, and `new` is `old` under another key.
    pub fn verify(&self) -> anyhow::Result<()> {
        self.old.verify()?;
        self.new.verify()?;
        let mut same = self.new.network.clone();
        same.key = self.old.network.key;
        if same != self.old.network || self.new.network.key == self.old.network.key {
            bail!("a key change must keep the document and change the key");
        }
        in_range(&self.new.network)
    }
}

/// Checks key changes, oldest first: each one, and that each goes on from the
/// one before. The last one.
pub fn verify_chain(chain: &[Rotation]) -> anyhow::Result<&Rotation> {
    for step in chain {
        step.verify()?;
    }
    if chain.windows(2).any(|pair| pair[0].new.network.key != pair[1].old.network.key) {
        bail!("the key changes do not follow each other");
    }
    chain.last().context("an empty key change")
}

/// Counters above this are refused: `set` must always find a higher one.
const MAX_COUNTER: u64 = u64::MAX / 2;

fn in_range(network: &Network) -> anyhow::Result<()> {
    if network.counter() > MAX_COUNTER {
        bail!("a document with a counter out of range");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member<'a> {
    pub id: EndpointId,
    pub name: &'a str,
    pub kind: Kind,
    /// Where it is reached: empty for a member on n0's relays (found by
    /// its id) and for devices.
    pub relays: &'a [RelayUrl],
    /// Holds no network key and reaches only managed members (`State::Managed`).
    pub managed: bool,
}

impl Member<'_> {
    /// The address to dial: the id and the member's relays.
    pub fn addr(&self) -> EndpointAddr {
        self.relays.iter().fold(EndpointAddr::new(self.id), |addr, url| addr.with_relay_url(url.clone()))
    }

    /// A machine that holds the network key: it may change the network.
    pub fn holds_key(&self) -> bool {
        self.kind == Kind::Machine && !self.managed
    }

    /// This member's record with other relays, managed or not as before.
    fn with_relays(&self, relays: Vec<RelayUrl>) -> State {
        let (name, kind) = (self.name.to_string(), self.kind);
        if self.managed {
            State::Managed { name, kind, relays }
        } else {
            State::member(name, kind, relays)
        }
    }
}

impl Network {
    /// A new network with one member: the machine that makes it.
    pub fn new(key: &SecretKey, name: &str, founder: EndpointId, founder_name: &str) -> Self {
        let mut network = Self { key: key.public(), name: name.into(), records: BTreeMap::new() };
        network.set(founder, State::Member { name: founder_name.into(), kind: Kind::Machine }, founder);
        network
    }

    /// The highest counter in the document.
    pub fn counter(&self) -> u64 {
        self.records.values().map(|r| r.stamp.counter).max().unwrap_or(0)
    }

    /// Changes `id`'s record, with a stamp above every other.
    pub fn set(&mut self, id: EndpointId, state: State, author: EndpointId) {
        let stamp = Stamp { counter: self.counter() + 1, author };
        self.records.insert(id, Record { state, stamp });
    }

    pub fn member(&self, id: &EndpointId) -> Option<Member<'_>> {
        match &self.records.get(id)?.state {
            State::Member { name, kind } => Some(Member { id: *id, name, kind: *kind, relays: &[], managed: false }),
            State::MemberAt { name, kind, relays } => Some(Member { id: *id, name, kind: *kind, relays, managed: false }),
            State::Managed { name, kind, relays } => Some(Member { id: *id, name, kind: *kind, relays, managed: true }),
            State::Removed => None,
        }
    }

    /// The address to dial `id` at: its relays from its record, if any.
    pub fn addr(&self, id: EndpointId) -> EndpointAddr {
        self.member(&id).map(|m| m.addr()).unwrap_or_else(|| EndpointAddr::new(id))
    }

    /// The relays of every machine, in order, once each: what a device's
    /// endpoint uses. Empty: the network is on n0's relays.
    pub fn relays(&self) -> Vec<RelayUrl> {
        let mut all: Vec<RelayUrl> = Vec::new();
        for url in self.machines().flat_map(|m| m.relays.iter()) {
            if !all.contains(url) {
                all.push(url.clone());
            }
        }
        all
    }

    /// Sets member `id`'s relays (a new record, by `author`) if they
    /// differ. True if the document changed.
    pub fn set_relays(&mut self, id: EndpointId, relays: &[RelayUrl], author: EndpointId) -> bool {
        let Some(m) = self.member(&id) else { return false };
        if m.relays == relays {
            return false;
        }
        let state = m.with_relays(relays.to_vec());
        self.set(id, state, author);
        true
    }

    /// Makes member `id` managed (a new record, by `author`). True if it
    /// changed; an error for a member that is not in the document.
    pub fn manage(&mut self, id: EndpointId, author: EndpointId) -> anyhow::Result<bool> {
        let m = self.member(&id).context("not a member of the network")?;
        if m.managed {
            return Ok(false);
        }
        let state = State::Managed { name: m.name.to_string(), kind: m.kind, relays: m.relays.to_vec() };
        self.set(id, state, author);
        Ok(true)
    }

    /// Gives member `id` another name (a new record, by `author`).
    pub fn rename(&mut self, id: EndpointId, new_name: String, author: EndpointId) {
        let Some(mut state) = self.records.get(&id).map(|r| r.state.clone()) else { return };
        match &mut state {
            State::Member { name, .. } | State::MemberAt { name, .. } | State::Managed { name, .. } => *name = new_name,
            State::Removed => return,
        }
        self.set(id, state, author);
    }

    /// Whether member `from` may make requests of member `to`: a managed
    /// member reaches only managed members, any other member reaches all.
    /// False for an id that is not a member.
    pub fn may_reach(&self, from: &EndpointId, to: &EndpointId) -> bool {
        match (self.member(from), self.member(to)) {
            (Some(from), Some(to)) => !from.managed || to.managed,
            _ => false,
        }
    }

    pub fn members(&self) -> impl Iterator<Item = Member<'_>> {
        self.records.keys().filter_map(|id| self.member(id))
    }

    /// Every machine: each runs etd and is reached by its name, managed or not.
    pub fn machines(&self) -> impl Iterator<Item = Member<'_>> {
        self.members().filter(|m| m.kind == Kind::Machine)
    }

    /// The other machines that `me` may make requests of (`may_reach`): all
    /// of them for one of the owner's members, the managed ones for a managed
    /// machine. What manymux's `hosts.toml` lists.
    pub fn reachable_machines(&self, me: EndpointId) -> impl Iterator<Item = Member<'_>> {
        self.machines().filter(move |m| m.id != me && self.may_reach(&me, &m.id))
    }

    /// The other machines on `me`'s side: managed if `me` is, else the
    /// owner's. What a machine sends on its own goes only to these: pushes,
    /// questions, Logbook transcripts. The owner's never go to a managed
    /// machine, and a managed machine's would be refused by the owner's.
    pub fn same_side_machines(&self, me: EndpointId) -> impl Iterator<Item = Member<'_>> {
        let managed = self.member(&me).is_some_and(|m| m.managed);
        self.machines().filter(move |m| m.id != me && m.managed == managed)
    }

    /// Members whose name is `who`, or whose id starts with `who` (8+ chars).
    pub fn find(&self, who: &str) -> Vec<Member<'_>> {
        self.members().filter(|m| m.name == who || (who.len() >= 8 && m.id.to_string().starts_with(who))).collect()
    }

    /// Takes every record of `other` that has a higher stamp. True if
    /// anything changed. Both must be the same network.
    pub fn merge(&mut self, other: &Network) -> anyhow::Result<bool> {
        if other.key != self.key {
            bail!("a document of another network");
        }
        in_range(other)?;
        let mut changed = false;
        for (id, theirs) in &other.records {
            let newer = self.records.get(id).is_none_or(|ours| theirs.stamp > ours.stamp);
            if newer {
                self.records.insert(*id, theirs.clone());
                changed = true;
            }
        }
        Ok(changed)
    }

    fn signing_bytes(&self) -> anyhow::Result<Vec<u8>> {
        // A BTreeMap keeps the encoding the same for the same content.
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn sign(self, key: &SecretKey) -> anyhow::Result<Signed> {
        if key.public() != self.key {
            bail!("not this network's key");
        }
        let signature = key.sign(&self.signing_bytes()?);
        Ok(Signed { network: self, signature })
    }
}

impl Signed {
    /// Checks that the network key signed this document.
    pub fn verify(&self) -> anyhow::Result<()> {
        let bytes = self.network.signing_bytes()?;
        self.network.key.verify(&bytes, &self.signature).ok().context("the network document's signature is not valid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(seed: u8) -> (SecretKey, EndpointId) {
        let key = SecretKey::from_bytes(&[seed; 32]);
        let id = key.public();
        (key, id)
    }

    #[test]
    fn sign_and_verify() {
        let (net, _) = id(1);
        let (_, a) = id(2);
        let signed = Network::new(&net, "home", a, "trigkey").sign(&net).unwrap();
        signed.verify().unwrap();
        let mut forged = signed.clone();
        forged.network.set(id(3).1, State::Member { name: "evil".into(), kind: Kind::Machine }, a);
        assert!(forged.verify().is_err(), "a changed document must not verify");
        assert!(Network::new(&net, "home", a, "t").sign(&id(9).0).is_err(), "only the network key signs");
    }

    #[test]
    fn concurrent_changes_both_survive() {
        let (net, _) = id(1);
        let (_, a) = id(2);
        let (_, b) = id(3);
        let mut on_a = Network::new(&net, "home", a, "trigkey");
        on_a.set(b, State::Member { name: "gmktec".into(), kind: Kind::Machine }, a);
        let mut on_b = on_a.clone();
        // At the same time: a adds a phone, b adds a laptop.
        on_a.set(id(4).1, State::Member { name: "phone".into(), kind: Kind::Device }, a);
        on_b.set(id(5).1, State::Member { name: "laptop".into(), kind: Kind::Machine }, b);
        let mut merged_a = on_a.clone();
        assert!(merged_a.merge(&on_b).unwrap());
        let mut merged_b = on_b.clone();
        assert!(merged_b.merge(&on_a).unwrap());
        assert_eq!(merged_a, merged_b, "both ends agree");
        assert_eq!(merged_a.members().count(), 4);
        assert!(!merged_a.clone().merge(&merged_b).unwrap(), "nothing new");
    }

    #[test]
    fn a_removal_wins_and_a_new_invite_comes_back() {
        let (net, _) = id(1);
        let (_, a) = id(2);
        let (_, phone) = id(4);
        let mut doc = Network::new(&net, "home", a, "trigkey");
        doc.set(phone, State::Member { name: "phone".into(), kind: Kind::Device }, a);
        let before = doc.clone();
        doc.set(phone, State::Removed, a);
        assert!(doc.member(&phone).is_none());
        // An old copy cannot bring it back.
        assert!(!doc.merge(&before).unwrap());
        assert!(doc.member(&phone).is_none());
        // A newer add (a new invite) does.
        doc.set(phone, State::Member { name: "phone".into(), kind: Kind::Device }, a);
        assert!(doc.member(&phone).is_some());
        assert_eq!(doc.find("phone").len(), 1);
        assert_eq!(doc.machines().count(), 1);
    }

    #[test]
    fn another_network_is_refused() {
        let (_, a) = id(2);
        let mut one = Network::new(&id(1).0, "one", a, "t");
        let two = Network::new(&id(7).0, "two", a, "t");
        assert!(one.merge(&two).is_err());
    }

    #[test]
    fn a_managed_member_reaches_only_managed_members() {
        let (net, _) = id(1);
        let (_, mine) = id(2);
        let (_, phone) = id(3);
        let (_, dads) = id(4);
        let (_, dads_app) = id(5);
        let mut doc = Network::new(&net, "home", mine, "trigkey");
        doc.set(phone, State::Member { name: "iPhone".into(), kind: Kind::Device }, mine);
        doc.set(dads, State::Member { name: "Dad".into(), kind: Kind::Machine }, mine);
        doc.set(dads_app, State::Member { name: "Dad app".into(), kind: Kind::Device }, mine);
        assert!(doc.may_reach(&dads, &mine), "before: every member reaches every member");

        assert!(doc.manage(dads, mine).unwrap());
        assert!(doc.manage(dads_app, mine).unwrap());
        assert!(!doc.manage(dads, mine).unwrap(), "already managed: no new record");
        assert!(doc.manage(id(9).1, mine).is_err(), "not a member");

        let dad = doc.member(&dads).unwrap();
        assert!(dad.managed && dad.kind == Kind::Machine && !dad.holds_key());
        assert_eq!(dad.name, "Dad", "the name is kept");
        assert!(doc.member(&mine).unwrap().holds_key());
        assert!(!doc.member(&phone).unwrap().holds_key(), "a device never holds it");

        // The owner's members reach everything.
        for from in [mine, phone] {
            for to in [mine, phone, dads, dads_app] {
                assert!(doc.may_reach(&from, &to));
            }
        }
        // Managed members reach only managed members.
        for from in [dads, dads_app] {
            assert!(!doc.may_reach(&from, &mine), "nothing of the owner's");
            assert!(!doc.may_reach(&from, &phone));
            assert!(doc.may_reach(&from, &dads), "the app reaches its own Mac");
        }
        assert!(!doc.may_reach(&id(9).1, &mine), "not a member: nothing");

        assert_eq!(doc.machines().count(), 2, "a managed machine is still a machine");
        let names = |it: Vec<Member<'_>>| it.iter().map(|m| m.name.to_string()).collect::<Vec<_>>();
        assert_eq!(names(doc.reachable_machines(mine).collect()), ["Dad"]);
        assert!(doc.reachable_machines(dads).next().is_none(), "the managed Mac reaches none of the owner's");
        assert!(doc.same_side_machines(mine).next().is_none(), "the owner's pushes never go to Dad");
        assert!(doc.same_side_machines(dads).next().is_none());

        // New relays keep it managed; a merge carries it; it signs.
        let relay: RelayUrl = "https://relay.example./".parse().unwrap();
        assert!(doc.set_relays(dads, std::slice::from_ref(&relay), mine));
        assert!(doc.member(&dads).unwrap().managed);
        let mut other = Network::new(&net, "home", mine, "trigkey");
        assert!(other.merge(&doc).unwrap());
        assert!(other.member(&dads).unwrap().managed);
        doc.sign(&net).unwrap().verify().unwrap();
    }

    #[test]
    fn managed_is_the_last_variant() {
        let (net, _) = id(1);
        let (_, a) = id(2);
        let (_, dads) = id(4);
        let mut doc = Network::new(&net, "home", a, "trigkey");
        doc.set(dads, State::Member { name: "Dad".into(), kind: Kind::Machine }, a);
        let before = postcard::to_stdvec(&doc).unwrap();
        doc.manage(dads, a).unwrap();
        // After Member (0), Removed (1) and MemberAt (2): older documents
        // keep their bytes, and decode here as before.
        assert_eq!(postcard::to_stdvec(&doc.records[&dads].state).unwrap()[0], 3);
        let back: Network = postcard::from_bytes(&before).unwrap();
        assert!(!back.member(&dads).unwrap().managed);
    }

    #[test]
    fn relays_in_records() {
        let (net, _) = id(1);
        let (_, a) = id(2);
        let (_, phone) = id(4);
        let mut doc = Network::new(&net, "home", a, "trigkey");
        doc.set(phone, State::Member { name: "phone".into(), kind: Kind::Device }, a);
        let plain = postcard::to_stdvec(&doc).unwrap();
        assert!(doc.relays().is_empty(), "no relays: n0");
        assert!(!doc.set_relays(a, &[], a), "nothing to change");
        let relay: RelayUrl = "https://relay.example./".parse().unwrap();
        assert!(doc.set_relays(a, std::slice::from_ref(&relay), a));
        assert!(!doc.set_relays(a, std::slice::from_ref(&relay), a), "the same relays: no new record");
        assert_eq!(doc.relays(), vec![relay.clone()]);
        assert_eq!(doc.member(&a).unwrap().name, "trigkey");
        assert_eq!(doc.addr(a).relay_urls().collect::<Vec<_>>(), vec![&relay]);
        assert_eq!(doc.addr(phone).relay_urls().count(), 0);
        // The new variant is the last one: older peers decode old records.
        assert_eq!(postcard::to_stdvec(&doc.records[&a].state).unwrap()[0], 2);
        let back: Network = postcard::from_bytes(&plain).unwrap();
        assert_eq!(back.relays(), Vec::<RelayUrl>::new());
        // Back to n0: a plain `Member` again.
        assert!(doc.set_relays(a, &[], a));
        assert!(matches!(doc.records[&a].state, State::Member { .. }));
        let signed = doc.sign(&net).unwrap();
        signed.verify().unwrap();
    }
    #[test]
    fn a_key_change_with_a_counter_out_of_range_is_refused() {
        let ((k1, a), (k2, _), (_, b)) = (id(1), id(2), id(3));
        let change = |counter: u64| {
            let mut old = Network::new(&k1, "net", a, "trigkey");
            old.records.insert(b, Record { state: State::Removed, stamp: Stamp { counter, author: a } });
            let mut new = old.clone();
            new.key = k2.public();
            Rotation { old: old.sign(&k1).unwrap(), new: new.sign(&k2).unwrap() }
        };
        assert!(change(MAX_COUNTER).verify().is_ok());
        // `set` would find no higher one.
        assert!(change(MAX_COUNTER + 1).verify().is_err());
        assert!(change(u64::MAX).verify().is_err());
    }
}
