# Security

A member of the network can do what you can do in a shell on **every machine** of the network: run commands, and write files in your home directory. Invite only your own devices and machines. Use `etd revoke` for a lost one.

The one exception is a **managed** member (`etd manage`, since 0.0.38): a machine you help someone with, such as a relative's Mac, and the E.T. app on it. Your machines and devices reach a managed machine as any other. A managed member reaches only managed members: your machines answer it nothing but `Ping` and `Network`. A managed machine holds no network key, so it cannot add, revoke or manage anyone.

- A new member needs an invite from an existing machine in the network: a one-time secret, valid for 10 minutes. etd keeps only its hash.
- iroh checks the keys of both ends (QUIC, TLS 1.3). Relays see only encrypted traffic.
- A member list counts only when the network key signed it. The phone checks the signature too.
- Only machines may change the member list (add, revoke). A phone or tablet may invite, but not revoke.
- A machine opens no TCP or UDP port to the members until its `ETD_FORWARD` or `etd expose` lists it. Then every member can reach those ports through it. Services on loopback open only by a rule that names them exactly (`127.0.0.1:47989`), never by a wildcard. `etd expose off` closes what `etd expose` opened: new connections are refused at once, and open TCP connections and UDP flows close within about a second. The same goes for a rule that a new `etd expose` list leaves out. What `ETD_FORWARD` also lists stays open. `etd forward` binds `127.0.0.1` only, and only while it runs; every user of that machine can use its ports then.
- `etd-ssh` talks to the local etd over a socket that only your user can open.
- Revoking a *machine* also moves the network to a new network key, because the revoked machine knows the old one. A machine that was offline gets the change when it starts again, from any machine that is online.
- Making a machine managed moves the network to a new key too, for the same reason. The managed machine gets the new document without the key (`NetworkMoved`) and deletes the old key. Until it is online again it keeps the old key, which no machine accepts any more.
- Managed machines are not grouped by person: two managed machines of different people could reach each other. A managed machine never gets your notes, questions or Logbook transcripts, and it is never an archive or the Board.
- The Logbook copies the full transcripts of the AI agents (Claude Code) in the manymux sessions of every machine to the archive machines, with all tool output: secrets that a session printed are in them too. Nothing is copied until you make a machine an archive (`etd logbook archive on`). The archive keeps them for your user only (mode 0600). Sessions marked "do not record" never leave their machine. A Logbook report sends digests of the transcripts to Claude (`claude -p`, on the archive machine's login), only when you ask for one.
- A machine that is lost while every other machine is offline can still sign changes until one of them revokes it. Revoke a lost machine soon.
