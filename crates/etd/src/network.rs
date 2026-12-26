//! This machine's copy of the network (et-proto `network`): files, the first
//! start, joining, and documents from other machines.
//!
//! Every read-change-write holds `network.lock`, so the daemon and a CLI
//! command (`etd revoke`) cannot overwrite each other's change.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::network::{verify_chain, Kind, Network, Record, Rotation, Signed, State};
use et_proto::{private, read_frame, write_frame, Request, Response, Ticket, ALPN};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId, PublicKey, RelayUrl, SecretKey, Signature};
use tracing::{debug, info, warn};

use crate::config::{self, Paths};
use crate::local::Connections;

/// An exclusive lock on `network.lock` until dropped (closing the file
/// releases it).
struct Lock {
    _file: fs::File,
}

impl Lock {
    fn take(paths: &Paths) -> anyhow::Result<Self> {
        private::make_dir(&paths.config)?;
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(paths.network_lock())?;
        // SAFETY: flock on a file descriptor we own; it is released on close.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!("lock {}: {}", paths.network_lock().display(), std::io::Error::last_os_error());
        }
        if let Err(e) = settle(paths) {
            debug!("network key: {e:#}");
        }
        Ok(Self { _file: file })
    }
}

/// The network document, checked. `None` before the first start.
pub fn load(paths: &Paths) -> anyhow::Result<Option<Signed>> {
    let Some(signed) = config::read_json::<Signed>(&paths.network())? else {
        return Ok(None);
    };
    signed.verify().with_context(|| format!("{}", paths.network().display()))?;
    Ok(Some(signed))
}

fn save(paths: &Paths, signed: &Signed) -> anyhow::Result<()> {
    config::write_json(&paths.network(), signed)
}

/// The network key. `None` on a managed machine, and before the first start.
pub fn load_key(paths: &Paths) -> anyhow::Result<Option<SecretKey>> {
    config::load_key(&paths.network_key())
}

fn save_key(paths: &Paths, key: &SecretKey) -> anyhow::Result<()> {
    Ok(private::write(&paths.network_key(), &key.to_bytes())?)
}

/// The network, made on the first start: this machine makes the network key
/// and becomes the first member, and the devices paired before the network
/// existed (`clients.json`) become members, so none must pair again.
pub fn ensure(paths: &Paths, me: EndpointId, host_name: &str) -> anyhow::Result<Signed> {
    let _lock = Lock::take(paths)?;
    if let Some(signed) = load(paths)? {
        // Its first start with an etd that keeps this list (0.0.48): what is
        // in its name until now counts as its own.
        if !paths.network_own().exists() {
            save_own(paths, &by(&signed.network, me))?;
        }
        return Ok(signed);
    }
    let key = SecretKey::generate();
    let mut network = Network::new(&key, host_name, me, host_name);
    let clients = config::load_clients(paths)?;
    for client in &clients {
        network.set(client.id, State::Member { name: client.name.clone(), kind: Kind::Device }, me);
    }
    let signed = network.sign(&key)?;
    save_key(paths, &key)?;
    save_own(paths, &by(&signed.network, me))?;
    save(paths, &signed)?;
    if !clients.is_empty() {
        fs::rename(paths.clients(), paths.clients().with_extension("json.migrated"))?;
    }
    info!("made network {} with {} member(s)", short(&signed.network.key), signed.network.members().count());
    Ok(signed)
}

/// This machine's name for a new network, or to join one: its host name
/// without the domain (macOS adds `.local`), as manymux calls it too.
pub fn machine_name() -> String {
    let host = crate::tmux::host_name();
    host.split('.').next().unwrap_or_default().to_string()
}

fn short(key: &iroh::PublicKey) -> String {
    key.fmt_short().to_string()
}

/// Changes the network on this machine (it must hold the network key), signs
/// it, and saves it. Returns the new document.
pub fn change(paths: &Paths, f: impl FnOnce(&mut Network) -> anyhow::Result<()>) -> anyhow::Result<Signed> {
    let _lock = Lock::take(paths)?;
    change_locked(paths, f)
}

/// `change`, for a caller that holds the lock.
fn change_locked(paths: &Paths, f: impl FnOnce(&mut Network) -> anyhow::Result<()>) -> anyhow::Result<Signed> {
    let signed = changed(paths, f)?;
    save(paths, &signed)?;
    Ok(signed)
}

/// The network with a change, signed, not saved yet. Its new records are
/// this machine's own (`moved`).
fn changed(paths: &Paths, f: impl FnOnce(&mut Network) -> anyhow::Result<()>) -> anyhow::Result<Signed> {
    let signed = load(paths)?.context("no network yet; start etd once")?;
    let key = load_key(paths)?.context("this machine has no network key, so it cannot change the network")?;
    let before = signed.network;
    let mut network = before.clone();
    f(&mut network)?;
    let new: Vec<_> = network.records.iter().filter(|(id, r)| before.records.get(*id) != Some(*r)).collect();
    if !new.is_empty() {
        let mut own = load_own(paths);
        own.extend(new.into_iter().map(|(id, r)| (*id, r.clone())));
        save_own(paths, &own)?;
    }
    network.sign(&key)
}

/// Writes `relays` into this machine's own record if it lists others.
/// True if the document changed (it then goes to the other machines). A
/// managed machine changes nothing: it holds no key.
pub fn set_own_relays(paths: &Paths, me: EndpointId, relays: &[RelayUrl]) -> anyhow::Result<bool> {
    let _lock = Lock::take(paths)?;
    let Some(signed) = load(paths)? else { return Ok(false) };
    if signed.network.member(&me).is_none_or(|m| m.relays == relays || !m.holds_key()) {
        return Ok(false);
    }
    change_locked(paths, |network| {
        network.set_relays(me, relays, me);
        Ok(())
    })?;
    Ok(true)
}

/// The longest name of a member, in characters: every member keeps the names
/// of all in its document.
const MAX_NAME: usize = 64;

/// A name for a new member: machines need a unique name (`etd-ssh` and
/// manymux address them by it); a device with a taken name gets " 2", " 3"…
/// A device's long name is cut; a machine must be given a shorter one.
pub fn unique_name(network: &Network, wanted: &str, kind: Kind) -> anyhow::Result<String> {
    let mut wanted = wanted.trim();
    if let Some((end, _)) = wanted.char_indices().nth(MAX_NAME) {
        if kind == Kind::Machine {
            bail!("a machine name may have at most {MAX_NAME} characters; give this machine another name (etd join --name …)");
        }
        wanted = wanted[..end].trim_end();
    }
    let taken = |name: &str| network.members().any(|m| m.name == name);
    if wanted.is_empty() {
        bail!("a member needs a name");
    }
    if wanted.chars().any(char::is_control) {
        bail!("a name must not contain control characters");
    }
    // manymux writes a session on another machine as `<machine>/<session>`,
    // and manymux's hosts.toml and etd-ssh take the name as one word. The
    // Board starts no task on a machine whose name `session_ok` refuses.
    if kind == Kind::Machine && !et_proto::board::session_ok(wanted) {
        bail!(
            "a machine name may have only letters, digits, '.', '_' and '-', and starts with a letter, a digit or '_': \
             {wanted:?}; give this machine another name (etd join --name …)"
        );
    }
    if !taken(wanted) {
        return Ok(wanted.into());
    }
    if kind == Kind::Machine {
        bail!("a member called {wanted} already exists; give this machine another name (etd join --name …)");
    }
    Ok((2..).map(|n| format!("{wanted} {n}")).find(|name| !taken(name)).expect("an unused number"))
}

/// Two machines can admit one each at the same moment, under one name. The
/// one with the older record keeps it, the others get `<name>-2`, … Every
/// machine that merges the two finds the same: also the stamp of the new
/// record is the same, with the author of the one before.
fn part_names(network: &mut Network) {
    let mut machines: Vec<_> = network.machines().map(|m| (network.records[&m.id].stamp, m.id, m.name.to_string())).collect();
    machines.sort();
    let mut kept = BTreeSet::new();
    for (stamp, id, name) in machines {
        if kept.insert(name.clone()) {
            continue;
        }
        let taken = |name: &str| network.members().any(|m| m.name == name);
        let numbered = |n: u32| {
            let end = format!("-{n}");
            name.chars().take(MAX_NAME - end.len()).chain(end.chars()).collect::<String>()
        };
        let free = (2..).map(numbered).find(|name| !taken(name)).expect("an unused number");
        warn!("two machines are called {name}: {} is {free} now", id.fmt_short());
        kept.insert(free.clone());
        network.rename(id, free, stamp.author);
    }
}

/// Adds a member that redeemed an invite. Returns the new document.
pub fn admit(paths: &Paths, me: EndpointId, id: EndpointId, name: &str, kind: Kind) -> anyhow::Result<Signed> {
    change(paths, |network| {
        if network.member(&id).is_some() {
            return Ok(());
        }
        let name = unique_name(network, name, kind)?;
        network.set(id, State::Member { name, kind }, me);
        Ok(())
    })
}

/// Removes members by name or id prefix (machines only: D1). Returns them.
/// Revoking a machine also moves the network to a new network key, because
/// the revoked machine holds the old one.
pub fn revoke(paths: &Paths, me: EndpointId, who: &str) -> anyhow::Result<Vec<(EndpointId, String)>> {
    let _lock = Lock::take(paths)?;
    let mut removed = Vec::new();
    let mut a_machine = false;
    let signed = changed(paths, |network| {
        let found: Vec<(EndpointId, String, Kind)> = network.find(who).iter().map(|m| (m.id, m.name.to_string(), m.kind)).collect();
        if found.is_empty() {
            bail!("no member matches {who:?}; see `etd members`");
        }
        if found.iter().any(|(id, _, _)| *id == me) {
            bail!("{who} is this machine; revoke it from another machine");
        }
        // A managed machine never held the current key: no new key for it.
        a_machine = found.iter().any(|(id, _, _)| network.member(id).is_some_and(|m| m.holds_key()));
        for (id, _, _) in &found {
            network.set(*id, State::Removed, me);
        }
        removed = found.into_iter().map(|(id, name, _)| (id, name)).collect();
        Ok(())
    })?;
    if a_machine {
        new_key_locked(paths, signed)?;
    } else {
        save(paths, &signed)?;
    }
    Ok(removed)
}

/// Makes members managed (`etd manage`, plans/003): by name or id prefix,
/// each one at least one member. A machine among them knew the network key,
/// so the network moves to a new one, as for a revoke; the managed machine
/// gets the new document without its secret (`NetworkMoved`). Returns the
/// members made managed now (not those that already were).
pub fn manage(paths: &Paths, me: EndpointId, who: &[&str]) -> anyhow::Result<Vec<(EndpointId, String)>> {
    if who.is_empty() {
        bail!("name the members to make managed; see `etd members`");
    }
    let _lock = Lock::take(paths)?;
    let mut made = Vec::new();
    let mut a_machine = false;
    let signed = changed(paths, |network| {
        for one in who {
            let found: Vec<(EndpointId, String, bool)> =
                network.find(one).iter().map(|m| (m.id, m.name.to_string(), m.holds_key())).collect();
            if found.is_empty() {
                bail!("no member matches {one:?}; see `etd members`");
            }
            if found.iter().any(|(id, _, _)| *id == me) {
                bail!("{one} is this machine; make it managed from another machine");
            }
            for (id, name, held) in found {
                if network.manage(id, me)? {
                    a_machine |= held;
                    made.push((id, name));
                }
            }
        }
        if network.machines().all(|m| !m.holds_key()) {
            bail!("no machine would hold the network key");
        }
        Ok(())
    })?;
    if a_machine {
        new_key_locked(paths, signed)?;
    } else {
        save(paths, &signed)?;
    }
    Ok(made)
}

/// Saves `signed` under a new network key, as one more key change. The caller
/// holds the lock.
fn new_key_locked(paths: &Paths, signed: Signed) -> anyhow::Result<()> {
    let key = SecretKey::generate();
    let mut chain = load_rotations(paths)?;
    chain.truncate(chain.iter().rposition(|r| r.new.network.key == signed.network.key).map_or(0, |last| last + 1));
    let mut network = signed.network.clone();
    network.key = key.public();
    chain.push(Rotation { old: signed, new: network.sign(&key)? });
    move_to(paths, &chain, &key)
}

/// Moves this machine to the last key of `chain`, whose secret is `key`. Three
/// files change; the write of `rotations.json` decides. etd stopped before
/// it: nothing changed. After it: `settle` does the rest at the next lock.
fn move_to(paths: &Paths, chain: &[Rotation], key: &SecretKey) -> anyhow::Result<()> {
    private::write(&paths.network_key_next(), &key.to_bytes())?;
    config::write_json(&paths.rotations(), &chain)?;
    settle(paths)
}

/// Finishes a key change that was cut off (`move_to`), if there is one. The
/// caller holds the lock.
fn settle(paths: &Paths) -> anyhow::Result<()> {
    let Some(local) = load(paths)? else { return Ok(()) };
    let next = config::load_key(&paths.network_key_next())?;
    let is_next = next.is_some();
    // Before etd 0.0.45 the new key went straight to its own file.
    let key = match next {
        Some(next) => Some(next),
        None => load_key(paths)?,
    };
    if let Some(key) = key.filter(|key| key.public() != local.network.key) {
        match load_rotations(paths)?.last() {
            Some(last) if last.new.network.key == key.public() => {
                let network = moved(&local.network, &load_own(paths), &last.new.network);
                save_key(paths, &key)?;
                save(paths, &network.sign(&key)?)?;
                info!("network key changed: {} → {}", short(&local.network.key), short(&key.public()));
            }
            _ if is_next => warn!("a network key change was cut off before it took place: nothing changed"),
            _ => {}
        }
    }
    if is_next {
        fs::remove_file(paths.network_key_next())?;
    }
    Ok(())
}

/// The document `new` under a new key, with the changes made here under the
/// old one meanwhile. `local` alone does not tell which those are: a record
/// only names its author, and a machine that was just revoked or made managed
/// can still sign, with the old key, one in anybody's name (Board #298). So
/// what stays is only:
/// - a record this machine wrote itself (`own`). When another one took its
///   place in `local`, its author brings that one, under the new key. Until
///   then the own one holds, but not over one that takes rights away;
/// - a record by anyone that only takes rights away (`only_less`).
///
/// Nothing stays about a member that `new` removed or made managed.
fn moved(local: &Network, own: &Records, new: &Network) -> Network {
    let less = |state: &State| matches!(state, State::Removed | State::Managed { .. });
    let mut network = new.clone();
    for (id, here) in &local.records {
        let theirs = new.records.get(id);
        let newer = |r: &Record| theirs.is_none_or(|theirs| r.stamp > theirs.stamp);
        let settled = theirs.is_some_and(|theirs| less(&theirs.state));
        let mine = own.get(id).filter(|mine| *mine == here || !less(&here.state));
        let stays = Some(here).filter(|r| only_less(new, id, &r.state)).or(mine).filter(|r| !settled && newer(r));
        if newer(here) && stays != Some(here) {
            warn!("key change: not kept: the record of {} by {} under the old key", id.fmt_short(), here.stamp.author.fmt_short());
        }
        if let Some(record) = stays {
            network.records.insert(*id, record.clone());
        }
    }
    part_names(&mut network);
    network
}

/// Whether `state` for `id` only takes rights away from what `network` says:
/// a removal, or a device made managed. Not for a machine that holds the key:
/// it goes only with a key change, so `network` would say it.
fn only_less(network: &Network, id: &EndpointId, state: &State) -> bool {
    match (network.member(id), state) {
        (None, State::Removed) => true,
        (Some(m), State::Removed) => !m.holds_key(),
        (Some(m), State::Managed { kind, .. }) => m.kind == Kind::Device && *kind == Kind::Device,
        _ => false,
    }
}

type Records = BTreeMap<EndpointId, Record>;

/// The records this machine wrote itself. A file that cannot be read must not
/// stop a key change: then none.
fn load_own(paths: &Paths) -> Records {
    config::read_json(&paths.network_own())
        .unwrap_or_else(|e| {
            warn!("{e:#}");
            None
        })
        .unwrap_or_default()
}

fn save_own(paths: &Paths, own: &Records) -> anyhow::Result<()> {
    config::write_json(&paths.network_own(), own)
}

/// Those records of `network` that name `me` as their author.
fn by(network: &Network, me: EndpointId) -> Records {
    network.records.iter().filter(|(_, r)| r.stamp.author == me).map(|(id, r)| (*id, r.clone())).collect()
}

/// The key changes `ours`, and `incoming` (checked) after them. `incoming`
/// can start later than ours do: what is before stays, for a machine that
/// was off all the time.
fn joined(mut ours: Vec<Rotation>, incoming: &[Rotation]) -> Vec<Rotation> {
    let from = incoming[0].old.network.key;
    let before = match ours.iter().position(|r| r.old.network.key == from) {
        Some(at) => at,
        None if ours.last().is_some_and(|r| r.new.network.key == from) => ours.len(),
        None => 0,
    };
    ours.truncate(before);
    ours.extend_from_slice(incoming);
    ours
}

/// The network's key changes, oldest first (empty if it never changed).
pub fn load_rotations(paths: &Paths) -> anyhow::Result<Vec<Rotation>> {
    Ok(config::read_json(&paths.rotations())?.unwrap_or_default())
}

/// Key changes from another machine (`NetworkRotate`): `chain` is the key
/// changes this machine lacks (from an older etd: all of the network), `key`
/// the secret half of the last new key. This machine moves from its key to
/// the last one. True if its copy changed.
///
/// Refused: a chain that does not pass through this machine's key (two
/// machines changed keys at once: a fork, fixed by hand), and a chain that
/// removes this machine or makes it managed (that one gets `NetworkMoved`,
/// without the key). A chain that ends at a key this machine already left
/// changes nothing (the sender is behind; it gets this machine's chain).
pub fn apply_rotation(paths: &Paths, me: EndpointId, chain: &[Rotation], key: &[u8; 32]) -> anyhow::Result<bool> {
    let last = verify_chain(chain)?;
    let key = SecretKey::from_bytes(key);
    if key.public() != last.new.network.key {
        bail!("the new network key does not match the new document");
    }
    let managed = |network: &Network| network.member(&me).is_some_and(|m| m.managed);
    if managed(&last.new.network) {
        bail!("this machine is managed: it takes no network key (NetworkMoved)");
    }
    let _lock = Lock::take(paths)?;
    let local = load(paths)?.context("no network")?;
    let current = local.network.key;
    if current == last.new.network.key {
        // Already moved: only the records can be new.
        return apply_locked(paths, &last.new);
    }
    if load_rotations(paths)?.iter().any(|r| r.old.network.key == last.new.network.key) {
        return Ok(false);
    }
    // Where this machine's key is in the chain.
    if !chain.iter().any(|r| r.old.network.key == current || r.new.network.key == current) {
        bail!(
            "network key fork: this machine has {}, the key changes go {}",
            short(&current),
            chain.iter().map(|r| short(&r.old.network.key)).chain([short(&last.new.network.key)]).collect::<Vec<_>>().join(" → ")
        );
    }
    if managed(&local.network) {
        bail!("this machine is managed: it takes no network key");
    }
    if last.new.network.member(&me).is_none() {
        bail!("this machine is removed from the network");
    }
    move_to(paths, &joined(load_rotations(paths)?, chain), &key)?;
    Ok(true)
}

/// Key changes from a machine with the key, on a managed machine
/// (`NetworkMoved`): `chain` as for `apply_rotation`, without a secret. This
/// machine takes the last document as it is (it cannot sign a merge) and
/// deletes any network key it still has from before it was made managed.
/// True if its copy changed.
pub fn apply_moved(paths: &Paths, me: EndpointId, chain: &[Rotation]) -> anyhow::Result<bool> {
    let last = verify_chain(chain)?;
    let _lock = Lock::take(paths)?;
    let local = load(paths)?.context("no network")?;
    let current = local.network.key;
    if current == last.new.network.key {
        return Ok(false);
    }
    if load_rotations(paths)?.iter().any(|r| r.old.network.key == last.new.network.key) {
        return Ok(false);
    }
    if !chain.iter().any(|r| r.old.network.key == current || r.new.network.key == current) {
        bail!("network key fork: this machine has {}, the key changes do not pass through it", short(&current));
    }
    match last.new.network.member(&me) {
        None => bail!("this machine is removed from the network"),
        Some(m) if !m.managed => bail!("this machine is not managed in the new document: it needs the key (NetworkRotate)"),
        Some(_) => {}
    }
    // An old key from before: `apply` would sign with it, and nothing here
    // may change the network now.
    match fs::remove_file(paths.network_key()) {
        Ok(()) => info!("network key deleted: this machine is managed"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("deleting the old network key"),
    }
    config::write_json(&paths.rotations(), &joined(load_rotations(paths)?, chain))?;
    save(paths, &last.new)?;
    info!("network key changed: {} → {} (managed: no key here)", short(&current), short(&last.new.network.key));
    Ok(true)
}

/// A document from another machine: checks it, merges it, and saves the
/// result signed again. True if this machine's copy changed.
pub fn apply(paths: &Paths, incoming: &Signed) -> anyhow::Result<bool> {
    let _lock = Lock::take(paths)?;
    apply_locked(paths, incoming)
}

fn apply_locked(paths: &Paths, incoming: &Signed) -> anyhow::Result<bool> {
    incoming.verify()?;
    let signed = load(paths)?.context("no network yet")?;
    let mut network = signed.network.clone();
    if !network.merge(&incoming.network)? {
        return Ok(false);
    }
    // A merge makes a document nobody signed yet: sign it with our copy of
    // the network key. A machine without it keeps the newer of the two.
    let signed = match load_key(paths)? {
        Some(key) => {
            part_names(&mut network);
            network.sign(&key)?
        }
        None if incoming.network.counter() > signed.network.counter() => incoming.clone(),
        None => return Ok(false),
    };
    save(paths, &signed)?;
    Ok(true)
}

/// Joins the network of the machine that made `url` (`etd invite --machine`),
/// as `name`, with `endpoint` (this machine's key). Replaces this machine's
/// own network, which must have no other members.
pub async fn join(endpoint: &Endpoint, paths: &Paths, url: &str, name: &str) -> anyhow::Result<Signed> {
    let me = endpoint.id();
    if let Some(own) = load(paths)? {
        if own.network.members().any(|m| m.id != me) {
            bail!(
                "this machine is already in a network with other members ({}); \
                 joining another would leave them. Remove ~/.config/etd/network.json first if you mean it",
                own.network.members().map(|m| m.name.to_string()).collect::<Vec<_>>().join(", ")
            );
        }
    }
    let ticket = Ticket::from_url(url)?;
    let conn = endpoint.connect(ticket.addr.clone(), ALPN).await.context("reach the inviting machine")?;
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &Request::Join { secret: ticket.secret, name: name.into(), kind: Kind::Machine }).await?;
    send.finish()?;
    let reply = read_frame::<Response>(&mut recv).await?.context("no answer to Join")?;
    conn.close(0u32.into(), b"joined");
    let (signed, key) = match reply {
        Response::Joined { network, network_key: Some(key) } => (network, SecretKey::from_bytes(&key)),
        Response::Joined { network_key: None, .. } => bail!("the invite was for a device, not a machine"),
        Response::Rejected(why) => bail!("{why}"),
        other => bail!("unexpected answer: {other:?}"),
    };
    signed.verify()?;
    if key.public() != signed.network.key {
        bail!("the network key does not match the network");
    }
    if signed.network.member(&me).is_none_or(|m| m.kind != Kind::Machine) {
        bail!("the network document does not list this machine");
    }
    let _lock = Lock::take(paths)?;
    save_key(paths, &key)?;
    // What it wrote was about the network it leaves.
    save_own(paths, &Records::new())?;
    save(paths, &signed)?;
    Ok(signed)
}

/// After a machine did not take the document: the first wait, then twice as
/// long each time, up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// The longest one send may take, with the dial.
const SEND_LIMIT: Duration = Duration::from_secs(60);

/// What each other machine has of the network. Each is sent to by itself: one
/// that is off brings the others nothing.
#[derive(Debug, Default)]
pub struct Peers(Mutex<HashMap<EndpointId, Peer>>);

#[derive(Debug, Default)]
struct Peer {
    /// The signature of the document it took last.
    has: Option<Signature>,
    /// The signature of the document sent last, taken or not. A newer one
    /// does not wait for `next`.
    tried: Option<Signature>,
    sending: bool,
    /// After a failed send: not before, and how long that wait was.
    next: Option<Instant>,
    wait: Duration,
    /// It was reached and said no (a key fork, say).
    refused: bool,
}

impl Peers {
    /// The machines that lack `signed`, to send it to now. Each counts as
    /// being sent to until `done`.
    fn due(&self, me: EndpointId, signed: &Signed, now: Instant) -> Vec<EndpointId> {
        let mut peers = self.0.lock().unwrap();
        // A managed machine holds no key, so it has no changes of its own to
        // send, and the owner's machines refuse its requests.
        let managed = signed.network.member(&me).is_none_or(|m| m.managed);
        let machines: Vec<EndpointId> = signed.network.machines().map(|m| m.id).filter(|id| *id != me && !managed).collect();
        peers.retain(|id, _| machines.contains(id));
        machines
            .into_iter()
            .filter(|id| {
                let peer = peers.entry(*id).or_default();
                let new = peer.tried.as_ref() != Some(&signed.signature);
                let due =
                    !peer.sending && peer.has.as_ref() != Some(&signed.signature) && (new || peer.next.is_none_or(|next| now >= next));
                peer.sending |= due;
                due
            })
            .collect()
    }

    /// The send of `signed` to `id` ended.
    fn done(&self, id: EndpointId, signed: &Signed, sent: &anyhow::Result<()>, now: Instant) {
        let mut peers = self.0.lock().unwrap();
        let Some(peer) = peers.get_mut(&id) else { return };
        peer.sending = false;
        let again = peer.tried.replace(signed.signature).as_ref() == Some(&signed.signature);
        match sent {
            Ok(()) => (peer.has, peer.next, peer.refused) = (Some(signed.signature), None, false),
            Err(e) => {
                peer.wait = if again && !peer.wait.is_zero() { (peer.wait * 2).min(RETRY_MAX) } else { RETRY_FIRST };
                peer.next = Some(now + peer.wait);
                peer.refused = e.is::<Refused>();
            }
        }
    }

    /// Machine `id` asks for the document: it is on, and may have missed a
    /// key change, which comes only with a send. So the next look sends to it,
    /// unless it said no before: then the wait stays, or two machines with a
    /// key fork would ask each other all the time. A managed machine gets it
    /// only if it lacks something: it must not make this machine work.
    pub fn asked(&self, id: EndpointId, managed: bool) {
        let mut peers = self.0.lock().unwrap();
        let Some(peer) = peers.get_mut(&id) else { return };
        if !managed {
            peer.has = None;
        }
        if !peer.refused {
            peer.next = None;
        }
    }
}

/// The other machine answered, and did not take it.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Sends `signed` to every other machine that lacks it, in the background.
/// Errors are logged: a machine that is off gets it later.
pub fn send_due(endpoint: &Endpoint, paths: &Paths, connections: &Arc<Connections>, peers: &Arc<Peers>, signed: &Signed) {
    for id in peers.due(endpoint.id(), signed, Instant::now()) {
        let (endpoint, paths, connections, peers, signed) =
            (endpoint.clone(), paths.clone(), connections.clone(), peers.clone(), signed.clone());
        tokio::spawn(async move {
            let sending = async { send_one(&connections.to(&endpoint, id).await?, &paths, id, &signed).await };
            let sent = tokio::time::timeout(SEND_LIMIT, sending).await.unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
            match &sent {
                Ok(()) => debug!("network sent to {}", id.fmt_short()),
                Err(e) => warn!("network not sent to {}: {e:#}", id.fmt_short()),
            }
            peers.done(id, &signed, &sent, Instant::now());
        });
    }
}

/// Where to dial member `id`: its relays from this machine's document (none
/// for a member on n0's: the address lookup finds it by id).
pub fn addr_of(paths: &Paths, id: EndpointId) -> EndpointAddr {
    match load(paths) {
        Ok(Some(signed)) => signed.network.addr(id),
        _ => EndpointAddr::new(id),
    }
}

/// Sends the document to one machine; first the key changes that it lacks, if
/// it has an older key.
async fn send_one(conn: &Connection, paths: &Paths, id: EndpointId, signed: &Signed) -> anyhow::Result<()> {
    let update = || Request::NetworkUpdate { network: signed.clone() };
    let refused = match call(conn, update()).await {
        Err(e) if e.is::<Refused>() => e,
        sent => return sent,
    };
    let theirs = match ask(conn, Request::Network).await? {
        Response::NetworkDoc(theirs) => theirs.network.key,
        other => bail!(Refused(format!("{other:?}"))),
    };
    if theirs == signed.network.key {
        return Err(refused);
    }
    let chain = lacking(&load_rotations(paths)?, &theirs, &signed.network.key).with_context(|| {
        Refused(format!("it has the network key {}, which is none before {}", short(&theirs), short(&signed.network.key)))
    })?;
    if load(paths)?.and_then(|s| s.network.member(&id).map(|m| m.managed)).unwrap_or(false) {
        // Managed: the key changes, never the key.
        call(conn, Request::NetworkMoved { chain }).await?;
    } else {
        let key = key_for(paths, id)?.with_context(|| format!("{} is not a machine of the network now", id.fmt_short()))?;
        call(conn, Request::NetworkRotate { chain, key }).await?;
    }
    call(conn, update()).await
}

/// The key changes from key `from` to key `to`. None: `from` is not before it.
fn lacking(chain: &[Rotation], from: &PublicKey, to: &PublicKey) -> Option<Vec<Rotation>> {
    let first = chain.iter().position(|r| r.old.network.key == *from)?;
    let last = chain.iter().rposition(|r| r.new.network.key == *to)?;
    chain.get(first..=last).map(<[Rotation]>::to_vec).filter(|chain| !chain.is_empty())
}

/// The network key's secret, for machine `id`: only if `id` is a machine of
/// the document on disk now, and the key on disk is that document's key.
/// A revoke writes the new key, then the new document, so a read between
/// the two sees keys that differ and sends nothing; the caller's copy of the
/// document (read earlier) is never trusted for this.
fn key_for(paths: &Paths, id: EndpointId) -> anyhow::Result<Option<[u8; 32]>> {
    let Some(current) = load(paths)? else { return Ok(None) };
    let Some(key) = load_key(paths)? else { return Ok(None) };
    let machine = current.network.member(&id).is_some_and(|m| m.holds_key());
    Ok((machine && key.public() == current.network.key).then(|| key.to_bytes()))
}

async fn ask(conn: &Connection, request: Request) -> anyhow::Result<Response> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &request).await?;
    send.finish()?;
    read_frame::<Response>(&mut recv).await?.context("no answer")
}

async fn call(conn: &Connection, request: Request) -> anyhow::Result<()> {
    match ask(conn, request).await? {
        Response::Pong => Ok(()),
        Response::Error(e) => bail!(Refused(e)),
        other => bail!(Refused(format!("{other:?}"))),
    }
}

/// Asks every other machine for its document and applies it (at start, so a
/// machine that was offline catches up at once, not when one sends to it).
pub async fn pull(endpoint: &Endpoint, paths: &Paths, connections: &Arc<Connections>) {
    let me = endpoint.id();
    let Ok(Some(signed)) = load(paths) else {
        return;
    };
    let mut tasks = tokio::task::JoinSet::new();
    for id in signed.network.machines().map(|m| m.id).filter(|id| *id != me) {
        let (endpoint, paths, connections) = (endpoint.clone(), paths.clone(), connections.clone());
        tasks.spawn(async move {
            let pulled = async {
                let conn = connections.to(&endpoint, id).await?;
                match tokio::time::timeout(SEND_LIMIT, ask(&conn, Request::Network)).await.context("timed out")?? {
                    // Another key: that machine sends the key change itself
                    // (it answers a machine's `Network` with a push).
                    Response::NetworkDoc(doc) => apply(&paths, &doc).or_else(|e| {
                        debug!("document of {} not applied: {e:#}", id.fmt_short());
                        Ok(false)
                    }),
                    other => bail!("{other:?}"),
                }
            };
            match pulled.await {
                Ok(true) => info!("network updated from {}", id.fmt_short()),
                Ok(false) => {}
                Err(e) => debug!("network not pulled from {}: {e:#}", id.fmt_short()),
            }
        });
    }
    tasks.join_all().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        (dir, paths)
    }

    #[test]
    fn first_start_moves_paired_devices_in() {
        let (_dir, paths) = paths();
        let me = SecretKey::generate().public();
        let phone = SecretKey::generate().public();
        config::add_client(&paths, phone, "iPhone").unwrap();
        let signed = ensure(&paths, me, "trigkey").unwrap();
        let names: Vec<_> = signed.network.members().map(|m| (m.name.to_string(), m.kind)).collect();
        assert!(names.contains(&("trigkey".into(), Kind::Machine)));
        assert!(names.contains(&("iPhone".into(), Kind::Device)));
        assert!(!paths.clients().exists(), "clients.json is moved aside");
        assert!(load_key(&paths).unwrap().is_some());
        // A second start keeps the same network.
        assert_eq!(ensure(&paths, me, "trigkey").unwrap(), signed);
    }

    #[test]
    fn a_key_that_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, paths) = paths();
        ensure(&paths, SecretKey::generate().public(), "trigkey").unwrap();
        assert!(load_key(&paths).unwrap().is_some());
        for mode in [0o644, 0o640, 0o604] {
            fs::set_permissions(paths.network_key(), fs::Permissions::from_mode(mode)).unwrap();
            let err = load_key(&paths).unwrap_err();
            assert!(format!("{err:#}").contains("chmod 600"), "{err:#}");
        }
    }

    #[test]
    fn names_and_revokes() {
        let (_dir, paths) = paths();
        let me = SecretKey::generate().public();
        ensure(&paths, me, "trigkey").unwrap();
        let p1 = SecretKey::generate().public();
        let p2 = SecretKey::generate().public();
        admit(&paths, me, p1, "iPhone", Kind::Device).unwrap();
        let signed = admit(&paths, me, p2, "iPhone", Kind::Device).unwrap();
        assert_eq!(signed.network.member(&p2).unwrap().name, "iPhone 2");
        let m = SecretKey::generate().public();
        assert!(admit(&paths, me, m, "trigkey", Kind::Machine).is_err(), "machine names are unique");
        assert!(admit(&paths, me, m, &"m".repeat(MAX_NAME + 1), Kind::Machine).is_err(), "too long");
        // A device's long name is cut, also inside another alphabet.
        let p3 = SecretKey::generate().public();
        let signed = admit(&paths, me, p3, &"é".repeat(5000), Kind::Device).unwrap();
        assert_eq!(signed.network.member(&p3).unwrap().name, "é".repeat(MAX_NAME));
        assert!(revoke(&paths, me, "trigkey").is_err(), "not this machine");
        assert_eq!(revoke(&paths, me, "iPhone 2").unwrap().len(), 1);
        assert!(load(&paths).unwrap().unwrap().network.member(&p2).is_none());
    }

    /// The Board starts no task on a machine whose name `session_ok` refuses,
    /// so none joins under such a name (Board #292).
    #[test]
    fn a_machine_joins_only_under_a_name_the_board_can_use() {
        let (_dir, paths) = paths();
        let me = SecretKey::generate().public();
        ensure(&paths, me, "trigkey").unwrap();
        for bad in [".", "..", ".hidden", "-x", "--help", "mac/mini", "two words", "a;b", "é"] {
            let id = SecretKey::generate().public();
            let err = admit(&paths, me, id, bad, Kind::Machine).unwrap_err();
            assert!(format!("{err:#}").contains("starts with a letter"), "{bad}: {err:#}");
            assert!(load(&paths).unwrap().unwrap().network.member(&id).is_none(), "{bad}");
        }
        for ok in ["mac-mini", "_box", "9front", "a.b-c_d", &"m".repeat(MAX_NAME)] {
            assert!(et_proto::board::session_ok(ok), "{ok}");
            let id = SecretKey::generate().public();
            let signed = admit(&paths, me, id, ok, Kind::Machine).unwrap();
            assert_eq!(signed.network.member(&id).unwrap().name, ok);
        }
        // No task starts on a device: its name is free text.
        let phone = SecretKey::generate().public();
        assert!(admit(&paths, me, phone, ".my iPhone", Kind::Device).is_ok());
    }

    /// The network key goes only to a machine of the network as it is on
    /// disk now: not to a revoked one, not to a device, and not while the key
    /// and the document disagree (half way through a revoke).
    #[test]
    fn key_only_for_current_machines() {
        let (_dir, paths) = paths();
        let me = SecretKey::generate().public();
        ensure(&paths, me, "trigkey").unwrap();
        let (gone, kept, phone) = (SecretKey::generate().public(), SecretKey::generate().public(), SecretKey::generate().public());
        admit(&paths, me, gone, "gmktec", Kind::Machine).unwrap();
        admit(&paths, me, kept, "mac-mini", Kind::Machine).unwrap();
        admit(&paths, me, phone, "iPhone", Kind::Device).unwrap();
        let old = load_key(&paths).unwrap().unwrap().to_bytes();
        assert_eq!(key_for(&paths, gone).unwrap(), Some(old));
        assert_eq!(key_for(&paths, phone).unwrap(), None, "a device never gets the key");

        revoke(&paths, me, "gmktec").unwrap();
        let new = load_key(&paths).unwrap().unwrap().to_bytes();
        assert_ne!(new, old, "revoking a machine changes the key");
        assert_eq!(key_for(&paths, gone).unwrap(), None, "the revoked machine gets nothing");
        assert_eq!(key_for(&paths, kept).unwrap(), Some(new));

        // A key on disk that is not the document's (a revoke between its two writes).
        save_key(&paths, &SecretKey::generate()).unwrap();
        assert_eq!(key_for(&paths, kept).unwrap(), None);
    }

    #[test]
    fn apply_merges_and_refuses_forgeries() {
        let (_dir_a, a) = paths();
        let (_dir_b, b) = paths();
        let ma = SecretKey::generate().public();
        let mb = SecretKey::generate().public();
        ensure(&a, ma, "trigkey").unwrap();
        // b has the same network (as after a join): copy the files.
        admit(&a, ma, mb, "gmktec", Kind::Machine).unwrap();
        fs::create_dir_all(&b.config).unwrap();
        fs::copy(a.network(), b.network()).unwrap();
        save_key(&b, &load_key(&a).unwrap().unwrap()).unwrap();
        // Both change at once; each applies the other's.
        let phone = SecretKey::generate().public();
        let laptop = SecretKey::generate().public();
        let from_a = admit(&a, ma, phone, "iPhone", Kind::Device).unwrap();
        let from_b = admit(&b, mb, laptop, "laptop", Kind::Machine).unwrap();
        assert!(apply(&a, &from_b).unwrap());
        assert!(apply(&b, &from_a).unwrap());
        assert_eq!(load(&a).unwrap().unwrap().network, load(&b).unwrap().unwrap().network);
        assert!(!apply(&a, &from_b).unwrap(), "nothing new");
        // A document signed with another key is refused.
        let other = Network::new(&SecretKey::generate(), "x", ma, "x").sign(&SecretKey::generate());
        assert!(other.is_err());
        let mut forged = from_a.clone();
        forged.network.set(SecretKey::generate().public(), State::Member { name: "evil".into(), kind: Kind::Machine }, ma);
        assert!(apply(&a, &forged).is_err());
    }

    /// `a`, `b` and `d` in one network, each with the network key.
    fn three() -> ([(tempfile::TempDir, Paths); 3], [EndpointId; 3]) {
        let machines = [paths(), paths(), paths()];
        let ids = [(); 3].map(|()| SecretKey::generate().public());
        let a = &machines[0].1;
        ensure(a, ids[0], "trigkey").unwrap();
        admit(a, ids[0], ids[1], "dads-mac", Kind::Machine).unwrap();
        admit(a, ids[0], ids[2], "gmktec", Kind::Machine).unwrap();
        for (_, other) in &machines[1..] {
            fs::create_dir_all(&other.config).unwrap();
            fs::copy(a.network(), other.network()).unwrap();
            save_key(other, &load_key(a).unwrap().unwrap()).unwrap();
        }
        (machines, ids)
    }

    /// A machine made managed still holds the old key until it hears of it:
    /// what it wrote meanwhile must not make it a full member again, nor
    /// bring in a machine of its own.
    #[test]
    fn a_managed_machine_cannot_undo_it_under_the_old_key() {
        let ([(_da, a), (_db, b), (_dd, d)], [ma, mb, md]) = three();
        let id = || SecretKey::generate().public();
        let (rogue, rogue2, phone) = (id(), id(), id());
        // d, still on the old key, has a change of its own.
        admit(&d, md, phone, "iPad", Kind::Device).unwrap();
        // b writes records with high counters, and d takes them.
        let from_b = change(&b, |network| {
            for _ in 0..10 {
                network.set(rogue, State::Member { name: "rogue".into(), kind: Kind::Machine }, mb);
            }
            // The rogue's own record: its author is in no other document.
            network.set(rogue2, State::Member { name: "rogue2".into(), kind: Kind::Machine }, rogue2);
            let relays = vec!["https://relay.example".parse().unwrap()];
            network.set(mb, State::MemberAt { name: "dads-mac".into(), kind: Kind::Machine, relays }, ma);
            Ok(())
        })
        .unwrap();
        assert!(apply(&d, &from_b).unwrap());

        assert_eq!(manage(&a, ma, &["dads-mac"]).unwrap().len(), 1);
        let chain = load_rotations(&a).unwrap();
        let key = load_key(&a).unwrap().unwrap().to_bytes();
        assert!(apply_rotation(&d, md, &chain, &key).unwrap());

        let after = load(&d).unwrap().unwrap().network;
        assert!(after.member(&mb).unwrap().managed, "b stays managed");
        assert!(after.member(&rogue).is_none(), "admitted by b");
        assert!(after.member(&rogue2).is_none(), "admitted by nobody the new document knows");
        assert!(after.member(&phone).is_some(), "d's own change stays");
        // And a, which gets d's document, keeps b managed too.
        apply(&a, &load(&d).unwrap().unwrap()).unwrap();
        assert_eq!(load(&a).unwrap().unwrap().network, after);

        // b is sent no key; one that comes all the same is not kept.
        let old = load_key(&b).unwrap().unwrap().to_bytes();
        let err = apply_rotation(&b, mb, &chain, &key).unwrap_err();
        assert!(format!("{err:#}").contains("managed"), "{err:#}");
        assert_eq!(load_key(&b).unwrap().unwrap().to_bytes(), old);
        assert!(apply_moved(&b, mb, &chain).unwrap());
        assert!(apply_rotation(&b, mb, &chain, &key).is_err(), "nor after it moved");
        assert!(load_key(&b).unwrap().is_none());
    }

    /// A record only names its author. Machine b, just made managed, still
    /// has the old key: what it sends d in the name of a or of d itself does
    /// not outlive the key change (Board #298).
    #[test]
    fn a_managed_machine_cannot_write_in_the_name_of_another() {
        let ([(_da, a), (_db, b), (_dd, d)], [ma, mb, md]) = three();
        let id = || SecretKey::generate().public();
        let (by_a, by_d, phone, tablet, lost) = (id(), id(), id(), id(), id());
        for (id, name) in [(phone, "iPhone"), (tablet, "iPad"), (lost, "old iPhone")] {
            admit(&d, md, id, name, Kind::Device).unwrap();
        }
        apply(&b, &load(&d).unwrap().unwrap()).unwrap();
        let from_b = change(&b, |network| {
            let rogue = |name: &str, kind| State::Member { name: name.into(), kind };
            network.set(by_a, rogue("rogue", Kind::Machine), ma);
            network.set(by_d, rogue("rogue2", Kind::Machine), md);
            // Over a record that d wrote.
            network.set(tablet, rogue("iPad", Kind::Machine), md);
            network.set(lost, State::Removed, ma);
            network.set(ma, State::Removed, md);
            Ok(())
        })
        .unwrap();
        assert!(apply(&d, &from_b).unwrap());

        manage(&a, ma, &["dads-mac"]).unwrap();
        let key = load_key(&a).unwrap().unwrap().to_bytes();
        assert!(apply_rotation(&d, md, &load_rotations(&a).unwrap(), &key).unwrap());
        let after = load(&d).unwrap().unwrap().network;
        assert!(after.member(&by_a).is_none(), "in the name of a");
        assert!(after.member(&by_d).is_none(), "in the name of d");
        assert!(after.member(&ma).unwrap().holds_key(), "a machine with the key goes only with a key change");
        assert!(after.member(&mb).unwrap().managed);
        assert_eq!(after.member(&phone).unwrap().name, "iPhone", "d admitted it");
        assert_eq!(after.member(&tablet).unwrap().kind, Kind::Device, "as d admitted it");
        assert!(after.member(&lost).is_none(), "a removal counts, whoever wrote it");
    }

    /// Machine `a` revokes a machine: the network has one more key.
    fn new_key(a: &Paths, me: EndpointId) -> [u8; 32] {
        admit(a, me, SecretKey::generate().public(), "spare", Kind::Machine).unwrap();
        revoke(a, me, "spare").unwrap();
        load_key(a).unwrap().unwrap().to_bytes()
    }

    /// A machine that gets only the key changes it lacks keeps those from
    /// before, for a machine that was off all the time.
    #[test]
    fn later_key_changes_go_after_the_earlier_ones() {
        let ([(_da, a), (_db, b), (_dd, d)], [ma, mb, md]) = three();
        manage(&a, ma, &["gmktec"]).unwrap();
        let first = load_key(&a).unwrap().unwrap().to_bytes();
        assert!(apply_rotation(&b, mb, &load_rotations(&a).unwrap(), &first).unwrap());
        new_key(&a, ma);
        let last = new_key(&a, ma);
        let chain = load_rotations(&a).unwrap();
        assert_eq!(chain.len(), 3);
        assert!(apply_rotation(&b, mb, &chain[1..], &last).unwrap());
        assert_eq!(load_rotations(&b).unwrap(), chain);
        // So with a managed machine, also when what comes overlaps.
        assert!(apply_moved(&d, md, &chain[..2]).unwrap());
        assert!(apply_moved(&d, md, &chain[1..]).unwrap());
        assert_eq!(load_rotations(&d).unwrap(), chain);
        assert_eq!(load(&d).unwrap().unwrap(), load(&a).unwrap().unwrap());
    }

    /// etd stopped after it wrote the new key, before the new document.
    #[test]
    fn a_key_change_that_was_cut_off_is_finished() {
        let ([(_da, a), ..], [ma, ..]) = three();
        admit(&a, ma, SecretKey::generate().public(), "spare", Kind::Machine).unwrap();
        let before = fs::read(a.network()).unwrap();
        revoke(&a, ma, "spare").unwrap();
        let after = load(&a).unwrap().unwrap();
        fs::write(a.network(), before).unwrap();
        let phone = SecretKey::generate().public();
        let signed = admit(&a, ma, phone, "iPhone", Kind::Device).unwrap();
        assert_eq!(signed.network.key, after.network.key);
        assert!(signed.network.find("spare").is_empty());
        assert_eq!(
            key_for(&a, load(&a).unwrap().unwrap().network.find("gmktec")[0].id).unwrap().map(|k| SecretKey::from_bytes(&k).public()),
            Some(after.network.key)
        );
    }

    #[test]
    fn a_managed_machine_leaves_its_relays_to_the_others() {
        let ([(_da, a), (_db, b), _], [ma, mb, _]) = three();
        manage(&a, ma, &["dads-mac"]).unwrap();
        assert!(apply_moved(&b, mb, &load_rotations(&a).unwrap()).unwrap());
        assert!(!set_own_relays(&b, mb, &["https://relay.example".parse().unwrap()]).unwrap());
    }

    /// Two machines admit a machine each at the same time, under one name.
    #[test]
    fn machines_that_got_one_name_at_once_end_with_two() {
        let ([(_da, a), (_db, b), (_dd, d)], [ma, mb, _]) = three();
        let (x, y) = (SecretKey::generate().public(), SecretKey::generate().public());
        let from_a = admit(&a, ma, x, "mini", Kind::Machine).unwrap();
        let from_b = admit(&b, mb, y, "mini", Kind::Machine).unwrap();
        assert!(apply(&a, &from_b).unwrap() && apply(&b, &from_a).unwrap());
        assert!(apply(&d, &from_a).unwrap() && apply(&d, &from_b).unwrap());
        let docs = [&a, &b, &d].map(|p| load(p).unwrap().unwrap().network);
        assert!(docs[0] == docs[1] && docs[0] == docs[2], "each finds the same names");
        let mut names = [x, y].map(|id| docs[0].member(&id).unwrap().name.to_string());
        names.sort();
        assert_eq!(names, ["mini", "mini-2"]);
        assert!(!apply(&a, &load(&b).unwrap().unwrap()).unwrap(), "and it stays so");
    }
    /// etd stopped before `rotations.json` was written: the revoke did not
    /// take place, and can be run again.
    #[test]
    fn a_key_change_that_did_not_take_place_leaves_nothing() {
        let ([(_da, a), ..], [ma, ..]) = three();
        let before = load(&a).unwrap().unwrap();
        private::write(&a.network_key_next(), &SecretKey::generate().to_bytes()).unwrap();
        set_own_relays(&a, ma, &[]).unwrap();
        assert!(!a.network_key_next().exists());
        assert_eq!(load(&a).unwrap().unwrap(), before);
        assert_eq!(load_key(&a).unwrap().unwrap().public(), before.network.key);
        assert_eq!(revoke(&a, ma, "gmktec").unwrap().len(), 1);
        assert_ne!(load(&a).unwrap().unwrap().network.key, before.network.key);
    }

    #[test]
    fn only_the_key_changes_that_a_machine_lacks() {
        let ([(_da, a), ..], [ma, ..]) = three();
        let mut keys = vec![load(&a).unwrap().unwrap().network.key];
        for _ in 0..3 {
            keys.push(SecretKey::from_bytes(&new_key(&a, ma)).public());
        }
        let chain = load_rotations(&a).unwrap();
        assert_eq!(lacking(&chain, &keys[0], &keys[3]).unwrap(), chain);
        assert_eq!(lacking(&chain, &keys[2], &keys[3]).unwrap(), chain[2..]);
        assert_eq!(lacking(&chain, &keys[0], &keys[2]).unwrap(), chain[..2]);
        assert_eq!(lacking(&chain, &keys[3], &keys[3]), None);
        assert_eq!(lacking(&chain, &keys[3], &keys[1]), None, "it is ahead");
        assert_eq!(lacking(&chain, &SecretKey::generate().public(), &keys[3]), None);
    }

    #[test]
    fn each_machine_has_its_own_wait() {
        let ([(_da, a), ..], [ma, mb, md]) = three();
        let (peers, now) = (Peers::default(), Instant::now());
        let at = |secs: u64| now + Duration::from_secs(secs);
        let doc = load(&a).unwrap().unwrap();
        let mut both = vec![mb, md];
        both.sort();
        assert_eq!(peers.due(ma, &doc, now), both);
        assert!(peers.due(ma, &doc, now).is_empty(), "being sent");
        let off = || Err(anyhow::anyhow!("off"));
        peers.done(mb, &doc, &Ok(()), now);
        peers.done(md, &doc, &off(), now);
        assert!(peers.due(ma, &doc, at(9)).is_empty());
        assert_eq!(peers.due(ma, &doc, at(10)), [md]);
        peers.done(md, &doc, &off(), at(10));
        assert!(peers.due(ma, &doc, at(29)).is_empty(), "20 s now");
        // It is on again, and asks.
        peers.asked(md, false);
        assert_eq!(peers.due(ma, &doc, at(12)), [md]);
        // It says no: its asking does not end the wait.
        peers.done(md, &doc, &Err(Refused("a fork".into()).into()), at(12));
        peers.asked(md, false);
        assert!(peers.due(ma, &doc, at(13)).is_empty());
        // One that has the document gets it again only if it holds the key.
        peers.asked(mb, true);
        assert!(peers.due(ma, &doc, at(13)).is_empty());
        peers.asked(mb, false);
        assert_eq!(peers.due(ma, &doc, at(13)), [mb]);
        // A new document goes to both at once, but not to one being sent to.
        // The late end of the older send does not count for the new one.
        let doc2 = admit(&a, ma, SecretKey::generate().public(), "iPhone", Kind::Device).unwrap();
        assert_eq!(peers.due(ma, &doc2, at(14)), [md]);
        peers.done(md, &doc2, &Ok(()), at(14));
        peers.done(mb, &doc, &off(), at(15));
        assert_eq!(peers.due(ma, &doc2, at(15)), [mb]);
        assert!(Peers::default().due(SecretKey::generate().public(), &doc2, now).is_empty(), "not a member");
    }
}
