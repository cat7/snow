//! A GeoPort Telecom Adapter on the modem port
//!
//! The adapter (the "pod") is a phone line interface whose modem is software: Apple's GeoPort
//! drivers stream the line's samples through the SCC, and on the Quadra 840AV the DSP3210 does
//! the modem's work. Emulated here is what the drivers need to find the adapter and start its
//! stream, and a phone line behind it.
//!
//! - DTR rising wakes the adapter, which answers with its ID packet: sync A5 5A, the ID 0001 (the
//!   original adapter), a second word whose low byte the adapter handler takes as a mode (2 to
//!   5), and the sum of the four bytes less one. The driver reads it either by DMA or by polling
//!   RR0, so the packet goes out 1 ms after the receiver switches to DMA, or at the first poll.
//! - A5 from the Mac, while the adapter is awake, starts the stream. The adapter clocks it, both
//!   ways, at 19200 bytes a second; DTR falling ends it.
//! - The adapter tells the 840AV it is there on the DSP's BIO3 pin (see `DspPort::set_pins()`).
//!
//! The phone line behind it reaches the lines of other emulators: those on this computer
//! through a small exchange on 127.0.0.1, and those on other computers through a phone book that
//! gives a number dialled the address of a line, which may take calls on a UDP port of its own
//! (see `LineConfig`).

use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::tickable::Ticks;

/// A number in the phone book of a GeoPort line: dialled, it calls the line at `address`, a host
/// name or IPv4 address and a UDP port, such as `example.org:47360`
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneBookEntry {
    pub number: String,
    pub address: String,
}

/// How a GeoPort line reaches the lines of emulators on other computers. Numbers not in the book
/// ring the lines on this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineConfig {
    /// The UDP port the line takes calls from other computers on, on all of this computer's
    /// network interfaces, from the book's addresses only. None: it only calls out.
    pub listen_port: Option<u16>,
    pub book: Vec<PhoneBookEntry>,
}

impl LineConfig {
    /// The ports of the exchange on this computer, which a listen port must keep out of
    pub const EXCHANGE_PORTS: std::ops::Range<u16> = EXCHANGE_PORTS;

    /// The listen port the router is asked to forward: none in the exchange's range
    pub fn forwarded_port(&self) -> Option<u16> {
        self.listen_port.filter(|p| !EXCHANGE_PORTS.contains(p))
    }

    /// What of a number a modem dials: its digits, *, # and A to D
    pub fn dialled(number: &str) -> String {
        number
            .chars()
            .filter(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | 'A'..='D'))
            .collect()
    }

    /// The book's entry for what the modem dialled
    pub fn lookup(&self, dialled: &str) -> Option<&PhoneBookEntry> {
        let dialled = Self::dialled(dialled);
        if dialled.is_empty() {
            return None;
        }
        self.book
            .iter()
            .find(|e| Self::dialled(&e.number) == dialled)
    }

    /// Why an address can't be one: it needs a host and a port
    pub fn check_address(address: &str) -> Result<(), String> {
        let (host, port) = address.trim().rsplit_once(':').ok_or_else(|| {
            "an address is a host and a port, such as example.org:47360".to_string()
        })?;
        if host.is_empty() {
            return Err("the address has no host".to_string());
        }
        port.parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .map(|_| ())
            .ok_or_else(|| format!("{port} is no UDP port"))
    }
}

/// The IPv4 addresses of a host and port; the lines' network socket is IPv4
fn resolve(address: &str) -> Vec<SocketAddr> {
    match address.trim().to_socket_addrs() {
        Ok(addrs) => addrs.filter(SocketAddr::is_ipv4).collect(),
        Err(e) => {
            log::warn!("GeoPort line: {} not found: {}", address, e);
            vec![]
        }
    }
}

/// The book's addresses as found, by the digits of their number. Looking up a host name may take
/// a while, so it is done on a thread of its own.
type Resolved = Arc<Mutex<Vec<(String, Vec<SocketAddr>)>>>;

fn resolve_book(config: &LineConfig) -> Resolved {
    let resolved: Resolved = Arc::default();
    if config.book.is_empty() {
        return resolved;
    }
    let book = config.book.clone();
    let out = resolved.clone();
    let _ = std::thread::Builder::new()
        .name("GeoPort phone book".into())
        .spawn(move || {
            for e in book {
                let addrs = resolve(&e.address);
                out.lock()
                    .unwrap()
                    .push((LineConfig::dialled(&e.number), addrs));
            }
        });
    resolved
}

/// The ID packet, for the original adapter
const ID_PACKET: [u8; 7] = {
    // Mode 4: 4-byte frames, a sample each way at 8 kHz
    let id = [0x00, 0x01, 0x00, 0x04];
    let sum = 0xFFu8
        .wrapping_add(id[0])
        .wrapping_add(id[1])
        .wrapping_add(id[2])
        .wrapping_add(id[3]);
    [0xA5, 0x5A, id[0], id[1], id[2], id[3], sum]
};

/// Bytes a second of the stream, each way
const STREAM_RATE: Ticks = 32000;

/// Bytes the receiver may hold before the adapter waits for the Mac to take them
const RX_ROOM: usize = 16;

/// Bytes the adapter's clock lets out that the Mac hasn't sent yet, at most, before the
/// Mac's stream comes
const TX_CREDIT_MAX: u32 = 64;

/// The same once the Mac sends its stream: a second. When the machine falls behind, the
/// frames and the bytes they are due catch up at once, and the Mac's DMA must take all of
/// them, or its block switches would move in the frames, to where the DSP writes.
const TX_CREDIT_LATE: u32 = STREAM_RATE as u32;

/// The ID packet, waiting for the driver to look for it, or when it goes out
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Reply {
    Unread,
    At(Ticks),
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GeoPortAdapter {
    /// DTR is high
    awake: bool,
    reply: Option<Reply>,
    /// When the stream's next byte is due, while it runs
    stream: Option<Ticks>,
    tx_credit: u32,
    #[serde(skip)]
    phase: u32,
    /// The high byte of the Mac's control word, in a frame being taken
    #[serde(skip)]
    tx_ctl: u8,
    /// Where the next byte from the Mac falls in its frame, once the stream's sync is past
    #[serde(skip)]
    tx_pos: Option<u8>,
    #[serde(skip)]
    tx_hi: u8,
    #[serde(skip)]
    line: Line,
    /// The Mac's sound frames clock the stream: the last frame's time, the time between
    /// frames, the bytes due by the last frame, and the bytes made due since the stream began
    #[serde(skip)]
    frame_at: Option<Ticks>,
    #[serde(skip)]
    frame_period: Ticks,
    #[serde(skip)]
    frame_target: u64,
    #[serde(skip)]
    made_due: u64,
    /// Bytes due that the receiver had no room for yet
    #[serde(skip)]
    rx_pending: u32,
    /// How the line reaches other computers, from the frontend
    #[serde(skip)]
    line_config: LineConfig,
    /// When the adapter last sent and took bytes: the place in its frame of a block switch
    #[serde(skip)]
    last_tick: Ticks,
    /// Moving the DMA's block switches to their places in the sound frames
    #[serde(skip)]
    switches: Switches,
    /// Bytes of the adapter's clock that let none out of the Mac, to move its switches later
    #[serde(skip)]
    tx_hold: u32,
}

/// Where the receive blocks of the stream's DMA switch in a sound frame: 9 ms in. The DSP
/// reads the block done before the frame, mostly at once, but busy (training a modem) as
/// late as some 7.5 ms in; and the switch must come before the next frame.
const RX_SWITCH_AT: u64 = 288;

/// Where the transmit blocks switch: as a frame begins. The DSP writes the next block
/// anywhere in the frame, as soon as the modem code gets to it, so the DMA sends the block
/// of the frame before while the DSP fills the other.
const TX_SWITCH_AT: u64 = 0;

/// Receive blocks to let by before moving the switches: the stream comes onto the frame
/// clock only after its first frames
const SWITCH_SETTLE: u32 = 50;

/// Where the DMA's block switches fall in the frames depends on when the driver started
/// it; the adapter moves them once, after the stream settled
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Switches {
    /// No receive block yet since the stream began
    #[default]
    Settling,
    /// Receive blocks since the stream began, and where in its frame the last one switched
    Counting {
        blocks: u32,
        last: u64,
    },
    /// The receive switches moved; receive blocks since, before the transmit switches move
    RxMoved {
        blocks: u32,
    },
    Done,
}

/// Bytes of the stream in a sound frame, each way: 80 frames of 4 bytes
const FRAME_BYTES: u64 = 320;

/// How far the stream's bytes run behind the sound frames. The DSP refills the block the
/// PSC's DMA sends from at each frame; this many bytes behind, the DMA never takes a block
/// the DSP is still writing (found by testing two machines on one line).
const FRAME_PHASE: u64 = 36;

/// Samples of delay on a call, 120 ms: the far end's samples wait in the inbox until it holds
/// this many, for the two emulators, each paced by its own sound output, run in bursts
const LINE_DELAY: usize = 960;

/// The most the inbox holds, 0.5 s
const LINE_INBOX_MAX: usize = 4000;

/// Samples past the delay the inbox may hold before this end counts as behind the far end,
/// 20 ms: then it runs as fast as it can until it has caught up
const LINE_SLACK: usize = 160;

/// The UDP ports on 127.0.0.1 the lines listen on, each taking the first one free: a line that
/// has dialled a number not in its phone book calls the others, and the first that isn't on a
/// call answers. So any such number reaches another emulator on this computer whose modem is
/// listening.
const EXCHANGE_PORTS: std::ops::Range<u16> = 47_360..47_376;

/// Samples of audio in a datagram, 5 ms
const DATAGRAM_SAMPLES: usize = 40;

/// The datagrams between lines: a magic, a kind, and for audio a sequence number (32-bit LE) and
/// the samples, 16-bit LE: the datagram's own, then those of the REDUNDANCY datagrams before it
const MAGIC: [u8; 4] = *b"SnwL";
const MSG_CALL: u8 = 1;
const MSG_ACCEPT: u8 = 2;
const MSG_AUDIO: u8 = 3;
const MSG_HANGUP: u8 = 4;

/// Datagrams before it whose samples a datagram carries too: up to this many lost in a row are
/// made up from the next, as a modem barely copes with a gap. Sent and taken by every line, it
/// costs three times the audio's bandwidth, about 0.45 Mbit/s each way with the headers.
const REDUNDANCY: usize = 2;

/// The most samples a gap of lost datagrams is filled with; a longer one is the far end that
/// stopped, which the line waits for
const LOST_FILL_MAX: usize = 50 * DATAGRAM_SAMPLES;

/// What a line heard from the exchange
#[derive(Debug, PartialEq, Eq)]
enum Signal {
    /// From there, through the network socket if true
    Call(SocketAddr, bool),
    Accept(SocketAddr, bool),
    Hangup,
}

/// A line's connection to the other lines: a socket on 127.0.0.1 for those on this computer, and
/// one on all interfaces for those elsewhere, bound on the listen port, or on any port once the
/// line calls out
#[derive(Debug)]
struct Exchange {
    ports: std::ops::Range<u16>,
    /// Bound once the line is in use; None after a failed try
    socket: Option<Option<UdpSocket>>,
    net: Option<Option<UdpSocket>>,
    config: LineConfig,
    resolved: Resolved,
    peer: Option<SocketAddr>,
    /// The far end of a call is reached through `net`
    peer_net: bool,
    /// The addresses of the book's number being called, while it rings
    target: Option<Vec<SocketAddr>>,
    /// Samples from the far end
    inbox: std::collections::VecDeque<i16>,
    /// The inbox has filled to its delay: samples are taken from it
    primed: bool,
    /// Samples for the far end, sent a datagram at a time
    outbox: Vec<i16>,
    /// The samples of the last datagrams sent, the latest first, to send again with the next
    sent: std::collections::VecDeque<Vec<i16>>,
    tx_seq: u32,
    /// The far end's next datagram
    rx_seq: Option<u32>,
    /// Datagrams of the call that never came
    lost: u64,
    /// What came in besides audio, for the line
    signals: Vec<Signal>,
}

impl Default for Exchange {
    fn default() -> Self {
        Self::new(LineConfig::default())
    }
}

impl Exchange {
    /// Whether this end has fallen behind the far end: more of its samples wait than the
    /// delay. A far end that cannot wait, such as an emulator on the host's clock, would
    /// otherwise run out of this end's samples, and the inbox overflow.
    fn behind(&self) -> bool {
        self.primed && self.peer.is_some() && self.inbox.len() > LINE_DELAY + LINE_SLACK
    }

    fn new(config: LineConfig) -> Self {
        Self {
            ports: EXCHANGE_PORTS,
            socket: None,
            net: None,
            resolved: resolve_book(&config),
            config,
            peer: None,
            peer_net: false,
            target: None,
            inbox: std::collections::VecDeque::new(),
            primed: false,
            outbox: Vec::new(),
            sent: std::collections::VecDeque::new(),
            tx_seq: 0,
            rx_seq: None,
            lost: 0,
            signals: Vec::new(),
        }
    }

    /// New settings: the book applies to the next call, a new listen port at once unless a
    /// call goes through the network socket
    fn set_config(&mut self, config: LineConfig) {
        if config.listen_port != self.config.listen_port && !(self.peer.is_some() && self.peer_net)
        {
            self.net = None;
        }
        self.resolved = resolve_book(&config);
        self.config = config;
    }

    fn socket(&mut self) -> Option<&UdpSocket> {
        let ports = self.ports.clone();
        self.socket
            .get_or_insert_with(|| {
                let s = ports
                    .into_iter()
                    .find_map(|p| UdpSocket::bind((Ipv4Addr::LOCALHOST, p)).ok());
                match &s {
                    Some(s) if s.set_nonblocking(true).is_ok() => {
                        log::info!("GeoPort line: on the exchange at {:?}", s.local_addr());
                    }
                    _ => log::warn!("GeoPort line: no exchange port free"),
                }
                s
            })
            .as_ref()
    }

    /// The socket for other computers: on the listen port, or any port to call out from
    fn net_socket(&mut self) -> Option<&UdpSocket> {
        // A port of the exchange is another line's on this computer
        let port = self
            .config
            .listen_port
            .filter(|p| !EXCHANGE_PORTS.contains(p));
        if self.config.listen_port.is_some() && port.is_none() && self.net.is_none() {
            log::warn!(
                "GeoPort line: UDP port {} is the exchange's: calls from other computers can't \
                 come in",
                self.config.listen_port.unwrap_or(0)
            );
        }
        self.net
            .get_or_insert_with(|| {
                let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port.unwrap_or(0)));
                match s {
                    Ok(s) if s.set_nonblocking(true).is_ok() => {
                        if port.is_some() {
                            log::info!(
                                "GeoPort line: takes calls from the phone book's addresses on \
                                 {:?}",
                                s.local_addr()
                            );
                        }
                        Some(s)
                    }
                    Ok(_) => None,
                    Err(e) => {
                        log::warn!(
                            "GeoPort line: can't take calls on UDP port {}: {}",
                            port.unwrap_or(0),
                            e
                        );
                        None
                    }
                }
            })
            .as_ref()
    }

    /// On the exchange, and on the listen port if there is one, to be called
    fn open(&mut self) {
        self.socket();
        if self.config.listen_port.is_some() {
            self.net_socket();
        }
    }

    fn send(&mut self, to: SocketAddr, net: bool, kind: u8, payload: &[u8]) {
        let sock = if net {
            self.net_socket()
        } else {
            self.socket()
        };
        let Some(sock) = sock else {
            return;
        };
        let mut msg = Vec::with_capacity(5 + payload.len());
        msg.extend_from_slice(&MAGIC);
        msg.push(kind);
        msg.extend_from_slice(payload);
        let _ = sock.send_to(&msg, to);
    }

    /// The addresses of a number in the book, as found
    fn addresses(&self, entry: &PhoneBookEntry) -> Vec<SocketAddr> {
        let digits = LineConfig::dialled(&entry.number);
        let found = self
            .resolved
            .lock()
            .unwrap()
            .iter()
            .find(|(d, _)| *d == digits)
            .map(|(_, a)| a.clone());
        // Not looked up yet: now
        found.unwrap_or_else(|| resolve(&entry.address))
    }

    /// Calls the number dialled: the book's line for it, or else every other line on this
    /// computer
    fn call(&mut self, dialled: &str) {
        if let Some(entry) = self.config.lookup(dialled).cloned() {
            let addrs = self.addresses(&entry);
            if addrs.is_empty() {
                log::warn!("GeoPort line: no address for {}", entry.address);
            }
            for &to in &addrs {
                self.send(to, true, MSG_CALL, &[]);
            }
            self.target = Some(addrs);
            return;
        }
        self.target = None;
        let Some(me) = self.socket().and_then(|s| s.local_addr().ok()) else {
            return;
        };
        for p in self.ports.clone() {
            if p != me.port() {
                self.send((Ipv4Addr::LOCALHOST, p).into(), false, MSG_CALL, &[]);
            }
        }
    }

    /// Whether a line that answers is the one called
    fn expects(&self, from: SocketAddr, net: bool) -> bool {
        match &self.target {
            Some(addrs) => net && addrs.iter().any(|a| a.ip() == from.ip()),
            None => from.ip().is_loopback(),
        }
    }

    /// Whether datagrams from there are this line's own
    fn own_address(&self, from: SocketAddr) -> bool {
        from.ip().is_loopback()
            && [&self.socket, &self.net].into_iter().any(|s| {
                s.as_ref()
                    .and_then(|s| s.as_ref())
                    .and_then(|s| s.local_addr().ok())
                    .is_some_and(|a| a.port() == from.port())
            })
    }

    /// Whether a call may come from there: this computer, or an address of the book
    fn admits(&self, from: SocketAddr) -> bool {
        from.ip().is_loopback()
            || self
                .resolved
                .lock()
                .unwrap()
                .iter()
                .any(|(_, addrs)| addrs.iter().any(|a| a.ip() == from.ip()))
    }

    fn connect(&mut self, peer: SocketAddr, net: bool) {
        self.peer = Some(peer);
        self.peer_net = net;
        self.target = None;
        self.inbox.clear();
        self.primed = false;
        self.outbox.clear();
        self.sent.clear();
        self.tx_seq = 0;
        self.rx_seq = None;
        self.lost = 0;
    }

    fn hang_up(&mut self) {
        if let Some(peer) = self.peer.take() {
            let net = self.peer_net;
            self.send(peer, net, MSG_HANGUP, &[]);
            self.call_ended();
        }
    }

    fn call_ended(&self) {
        if self.lost > 0 {
            log::info!(
                "GeoPort line: {} datagrams from the far end were lost on the call",
                self.lost
            );
        }
    }

    /// Takes what came in: audio from the far end goes in the inbox, the rest in `signals`
    fn poll(&mut self) {
        let mut buf = [0u8; 2048];
        for net in [false, true] {
            loop {
                let sock = if net { &self.net } else { &self.socket };
                let Some(Some(sock)) = sock else {
                    break;
                };
                let Ok((n, from)) = sock.recv_from(&mut buf) else {
                    break;
                };
                self.datagram(&buf[..n], from, net);
            }
        }
    }

    fn datagram(&mut self, msg: &[u8], from: SocketAddr, net: bool) {
        if msg.len() < 5 || msg[..4] != MAGIC {
            return;
        }
        let from_peer = self.peer == Some(from);
        match msg[4] {
            // Its own call, to the port it takes calls on
            MSG_CALL if self.own_address(from) => (),
            MSG_CALL if self.admits(from) => self.signals.push(Signal::Call(from, net)),
            MSG_CALL => log::info!("GeoPort line: a call from {}, not in the phone book", from),
            MSG_ACCEPT if self.expects(from, net) || from_peer => {
                self.signals.push(Signal::Accept(from, net));
            }
            // A line that wasn't called: tell it to hang up
            MSG_ACCEPT => self.send(from, net, MSG_HANGUP, &[]),
            MSG_HANGUP if from_peer => {
                self.peer = None;
                self.call_ended();
                self.signals.push(Signal::Hangup);
            }
            MSG_AUDIO if from_peer && msg.len() >= 9 => {
                let seq = u32::from_le_bytes([msg[5], msg[6], msg[7], msg[8]]);
                let samples: Vec<i16> = msg[9..]
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]))
                    .collect();
                // The datagram's own samples, then those of the ones before it
                let block = |back: usize| {
                    samples.get(back * DATAGRAM_SAMPLES..(back + 1) * DATAGRAM_SAMPLES)
                };
                let Some(own) = block(0) else {
                    return;
                };
                if let Some(next) = self.rx_seq {
                    let ahead = seq.wrapping_sub(next);
                    if ahead >= 1 << 31 {
                        // Late, its place already filled
                        return;
                    }
                    // Those that didn't come: from this one if it carries them, or else
                    // silence, which the line goes on with
                    let missing = ahead as usize;
                    let mut silent = 0;
                    for back in (1..=missing).rev() {
                        match block(back) {
                            Some(b) => self.inbox.extend(b.iter().copied()),
                            None => {
                                silent += 1;
                                if silent * DATAGRAM_SAMPLES <= LOST_FILL_MAX {
                                    self.inbox.extend(std::iter::repeat_n(0, DATAGRAM_SAMPLES));
                                }
                            }
                        }
                    }
                    self.lost += silent as u64;
                }
                self.rx_seq = Some(seq.wrapping_add(1));
                self.inbox.extend(own.iter().copied());
                if self.inbox.len() > LINE_INBOX_MAX {
                    log::warn!(
                        "GeoPort line: {} samples from the far end dropped",
                        self.inbox.len() - LINE_INBOX_MAX
                    );
                }
                while self.inbox.len() > LINE_INBOX_MAX {
                    self.inbox.pop_front();
                }
            }
            _ => (),
        }
    }

    /// A sample from this end
    fn put(&mut self, v: i16) {
        let Some(peer) = self.peer else {
            return;
        };
        self.outbox.push(v);
        if self.outbox.len() >= DATAGRAM_SAMPLES {
            let own = std::mem::take(&mut self.outbox);
            let mut payload = Vec::with_capacity(4 + 2 * DATAGRAM_SAMPLES * (1 + REDUNDANCY));
            payload.extend_from_slice(&self.tx_seq.to_le_bytes());
            for v in std::iter::once(&own).chain(&self.sent).flatten() {
                payload.extend_from_slice(&v.to_le_bytes());
            }
            self.sent.push_front(own);
            self.sent.truncate(REDUNDANCY);
            self.tx_seq = self.tx_seq.wrapping_add(1);
            let net = self.peer_net;
            self.send(peer, net, MSG_AUDIO, &payload);
        }
    }

    /// A sample from the far end, LINE_DELAY behind. With none there, the far end fell
    /// behind: the line is the two machines' clock, as a real line's samples are the two
    /// modems', so this end waits for it: a window that stalls pauses the other, and neither
    /// end makes up or drops samples, which the modems would hear as a dropout. The samples on
    /// the way both ways stay twice the delay, so the two ends never wait for each other at
    /// once. Only a far end stopped for LINE_WAIT, paused or closed, gets silence.
    fn take(&mut self) -> i16 {
        const LINE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
        if !self.primed {
            if self.inbox.len() < LINE_DELAY {
                return 0;
            }
            self.primed = true;
        }
        if self.inbox.is_empty() && self.peer.is_some() {
            let until = std::time::Instant::now() + LINE_WAIT;
            while self.inbox.is_empty() && self.peer.is_some() && std::time::Instant::now() < until
            {
                std::thread::sleep(std::time::Duration::from_micros(200));
                self.poll();
            }
        }
        self.inbox.pop_front().unwrap_or_else(|| {
            // The far end is gone or stopped: wait for the delay to fill again
            if self.peer.is_some() {
                log::warn!(
                    "GeoPort line: no samples from the far end for {:?}",
                    LINE_WAIT
                );
            }
            self.primed = false;
            0
        })
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.hang_up();
    }
}

/// The phone line behind the adapter: a dial tone until the modem dials, then ringback until
/// another line answers
#[derive(Debug)]
struct Line {
    exchange: Exchange,
    state: LineState,
    /// The Mac's hook relay, once its control word told
    off_hook: Option<bool>,
    /// While it rings: the caller, and the sample of its last call
    caller: Option<(SocketAddr, bool, u32)>,
    /// Samples since the state began
    t: u32,
    dtmf: Dtmf,
    /// The rx frame being sent: its sample
    sample: u16,
    noise: u32,
    echo: std::collections::VecDeque<i16>,
}

impl Default for Line {
    fn default() -> Self {
        Self::new(LineConfig::default())
    }
}

impl Line {
    fn new(config: LineConfig) -> Self {
        Self {
            exchange: Exchange::new(config),
            state: LineState::default(),
            off_hook: None,
            caller: None,
            t: 0,
            dtmf: Dtmf::default(),
            sample: 0,
            noise: 1,
            echo: std::collections::VecDeque::new(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum LineState {
    #[default]
    DialTone,
    /// On-hook, no call
    Idle,
    /// On-hook, a call coming in
    Ringing,
    /// Digits have come; ringback starts when they stop
    Dialling,
    Ringback,
    /// Put through to another line
    Connected,
    /// The far end hung up
    Silent,
}

/// Samples a second on the line
const LINE_RATE: u32 = 8000;

/// The Mac's control word, once every 80 frames: bit 15 marks it, bit 0 is the hook relay
const CONTROL_WORD: u16 = 0x8000;
const CONTROL_OFF_HOOK: u16 = 0x0001;

/// The adapter's ring detector is bit 0 of its samples: the ring voltage rectified, pulses at
/// twice its 20 Hz, which the driver times. It rings 2 s on, 4 s off.
const RING_PULSE: u32 = LINE_RATE / 40;
/// A caller calls again every ring; with none for this long, it gave up
const RING_GIVE_UP: u32 = 9 * LINE_RATE;

impl Line {
    fn tone(t: u32, f1: f64, f2: f64) -> i16 {
        let t = f64::from(t) / f64::from(LINE_RATE);
        let v = ((2.0 * std::f64::consts::PI * f1 * t).sin()
            + (2.0 * std::f64::consts::PI * f2 * t).sin())
            * 4000.0;
        v as i16
    }

    /// The next sample to the Mac, with the echo and the faint noise of a real line: the
    /// modem's software measures the line's levels, and a level of exactly 0 hangs its DSP
    /// code
    fn next(&mut self) -> i16 {
        const NOISE: i32 = 128;
        let v = self.next_clean();
        // The hybrid's echo of what the Mac sends, 1 ms on, at -20 dB
        let echo = self
            .echo
            .get(self.echo.len().wrapping_sub(8))
            .copied()
            .unwrap_or(0)
            / 10;
        self.noise = self.noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let n = ((((self.noise >> 16) & 0xFFFF) as i32 * (2 * NOISE + 1)) >> 16) - NOISE;
        let v = v.saturating_add(echo).saturating_add(n as i16);
        // Bit 0 is the ring detector
        let ring = self.state == LineState::Ringing
            && self.t % (6 * LINE_RATE) < 2 * LINE_RATE
            && self.t % RING_PULSE < RING_PULSE / 2;
        (v & !1) | i16::from(ring)
    }

    /// The Mac's control word
    fn control(&mut self, word: u16) {
        if word & CONTROL_WORD == 0 {
            return;
        }
        let off = word & CONTROL_OFF_HOOK != 0;
        if self.off_hook == Some(off) {
            return;
        }
        self.off_hook = Some(off);
        if off {
            if let (LineState::Ringing, Some((from, net, _))) = (self.state, self.caller.take()) {
                log::info!("GeoPort line: answered the call from {}", from);
                self.exchange.connect(from, net);
                self.exchange.send(from, net, MSG_ACCEPT, &[]);
                self.state = LineState::Connected;
            } else if self.state == LineState::Idle {
                self.state = LineState::DialTone;
                self.dtmf = Dtmf::default();
                self.t = 0;
            }
        } else {
            // Hung up: a call, or one being dialled
            self.exchange.hang_up();
            self.exchange.target = None;
            self.caller = None;
            self.state = LineState::Idle;
            self.t = 0;
        }
    }

    /// What came from the exchange, every datagram's worth of samples
    fn poll(&mut self) {
        // On the exchange from the first sample, to be called
        self.exchange.open();
        if !(self.t as usize).is_multiple_of(DATAGRAM_SAMPLES) {
            return;
        }
        self.exchange.poll();
        for sig in std::mem::take(&mut self.exchange.signals) {
            match (sig, self.state) {
                // Ringing on-hook, till the Mac answers
                (Signal::Call(from, net), LineState::Idle) => {
                    log::info!("GeoPort line: a call from {}, ringing", from);
                    self.state = LineState::Ringing;
                    self.t = 0;
                    self.caller = Some((from, net, 0));
                }
                (Signal::Call(from, net), LineState::Ringing) => {
                    if self.caller.is_some_and(|c| c.0 == from) {
                        self.caller = Some((from, net, self.t));
                    }
                }
                // Off-hook, or a Mac that doesn't tell: put through
                (Signal::Call(from, net), LineState::DialTone | LineState::Silent) => {
                    log::info!("GeoPort line: a call from {}, put through", from);
                    self.exchange.connect(from, net);
                    self.exchange.send(from, net, MSG_ACCEPT, &[]);
                    self.state = LineState::Connected;
                }
                (Signal::Accept(from, net), LineState::Ringback) => {
                    log::info!("GeoPort line: {} answered", from);
                    self.exchange.connect(from, net);
                    self.state = LineState::Connected;
                }
                // A second line answered too late
                (Signal::Accept(from, net), _) if self.exchange.peer != Some(from) => {
                    self.exchange.send(from, net, MSG_HANGUP, &[]);
                }
                (Signal::Hangup, _) => {
                    log::info!("GeoPort line: the far end hung up");
                    self.state = LineState::Silent;
                }
                _ => (),
            }
        }
    }

    fn next_clean(&mut self) -> i16 {
        self.t = self.t.wrapping_add(1);
        self.poll();
        match self.state {
            LineState::Connected => self.exchange.take(),
            LineState::Silent | LineState::Idle => 0,
            LineState::Ringing => {
                if self
                    .caller
                    .is_none_or(|c| self.t.wrapping_sub(c.2) > RING_GIVE_UP)
                {
                    log::info!("GeoPort line: the caller gave up");
                    self.caller = None;
                    self.state = LineState::Idle;
                }
                0
            }
            LineState::DialTone => Self::tone(self.t, 350.0, 440.0),
            LineState::Dialling => {
                // 3 s after the last digit, the far end rings
                if self.dtmf.since_digit > 3 * LINE_RATE {
                    match self.exchange.config.lookup(&self.dtmf.digits) {
                        Some(e) => log::info!(
                            "GeoPort line: dialled {}, calling {}",
                            self.dtmf.digits,
                            e.address
                        ),
                        None => log::info!("GeoPort line: dialled {}", self.dtmf.digits),
                    }
                    self.state = LineState::Ringback;
                    self.t = 0;
                }
                0
            }
            // 2 s on, 4 s off; each ring calls the other lines again
            LineState::Ringback => {
                let ring = self.t % (6 * LINE_RATE);
                if ring == 1 {
                    let dialled = self.dtmf.digits.clone();
                    self.exchange.call(&dialled);
                }
                if ring < 2 * LINE_RATE {
                    Self::tone(self.t, 440.0, 480.0)
                } else {
                    0
                }
            }
        }
    }

    /// A sample from the Mac
    fn heard(&mut self, v: i16) {
        self.echo.push_back(v);
        if self.echo.len() > 8 {
            self.echo.pop_front();
        }
        if self.state == LineState::Connected {
            self.exchange.put(v);
            return;
        }
        if let Some(d) = self.dtmf.feed(v) {
            log::debug!("GeoPort line: digit {}", d);
            match self.state {
                LineState::DialTone => {
                    self.state = LineState::Dialling;
                    self.t = 0;
                }
                // Dialling again while it rings, or after the far end hung up, without the
                // modem letting go of the line: a new number
                LineState::Ringback | LineState::Silent => {
                    self.dtmf.digits = d.to_string();
                    self.exchange.target = None;
                    self.state = LineState::Dialling;
                    self.t = 0;
                }
                LineState::Dialling
                | LineState::Connected
                | LineState::Idle
                | LineState::Ringing => (),
            }
        }
    }
}

/// A DTMF detector: Goertzel filters over blocks of 205 samples
#[derive(Debug, Default)]
struct Dtmf {
    block: Vec<i16>,
    /// The digit the last block heard, and the one before
    last: Option<char>,
    held: Option<char>,
    digits: String,
    since_digit: u32,
}

impl Dtmf {
    const N: usize = 205;
    const LOW: [f64; 4] = [697.0, 770.0, 852.0, 941.0];
    const HIGH: [f64; 4] = [1209.0, 1336.0, 1477.0, 1633.0];
    const KEYS: [[char; 4]; 4] = [
        ['1', '2', '3', 'A'],
        ['4', '5', '6', 'B'],
        ['7', '8', '9', 'C'],
        ['*', '0', '#', 'D'],
    ];

    /// The power of a tone in the block, as a share of the mean square
    fn power(x: &[i16], f: f64) -> f64 {
        let k = 2.0 * (2.0 * std::f64::consts::PI * f / f64::from(LINE_RATE)).cos();
        let (mut a, mut b) = (0.0, 0.0);
        for &v in x {
            let n = f64::from(v) + k * a - b;
            b = a;
            a = n;
        }
        let n = x.len() as f64;
        2.0 * (k * a).mul_add(-b, a.mul_add(a, b * b)) / (n * n)
    }

    /// Takes a sample; returns a digit when one starts
    fn feed(&mut self, v: i16) -> Option<char> {
        self.since_digit = self.since_digit.saturating_add(1);
        self.block.push(v);
        if self.block.len() < Self::N {
            return None;
        }
        let x = std::mem::take(&mut self.block);
        let ms = x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / x.len() as f64;
        let best = |fs: &[f64; 4]| {
            fs.iter()
                .enumerate()
                .map(|(i, &f)| (i, Self::power(&x, f)))
                .fold((0, 0.0), |m, p| if p.1 > m.1 { p } else { m })
        };
        let (lo, plo) = best(&Self::LOW);
        let (hi, phi) = best(&Self::HIGH);
        let now =
            (ms > 300.0 * 300.0 && plo + phi > 0.25 * ms && plo > 0.08 * ms && phi > 0.08 * ms)
                .then_some(Self::KEYS[lo][hi]);
        let prev = self.last;
        self.last = now;
        // Two blocks alike make a digit; a gap between digits
        if let Some(d) = now
            && now == prev
            && self.held != now
        {
            self.held = now;
            self.since_digit = 0;
            self.digits.push(d);
            return now;
        }
        if now.is_none() && prev.is_none() {
            self.held = None;
        }
        None
    }
}

impl GeoPortAdapter {
    /// A byte of the stream from the Mac: frames of its control word and a sample, both 16-bit
    /// big-endian, after a 5A
    fn stream_byte(&mut self, val: u8) {
        match self.tx_pos {
            None => {
                if val == 0x5A {
                    self.tx_pos = Some(0);
                }
            }
            Some(pos) => {
                match pos {
                    0 => self.tx_ctl = val,
                    1 => self.line.control(u16::from_be_bytes([self.tx_ctl, val])),
                    2 => self.tx_hi = val,
                    3 => self.line.heard(i16::from_be_bytes([self.tx_hi, val])),
                    _ => (),
                }
                self.tx_pos = Some((pos + 1) % 4);
            }
        }
    }
}

impl GeoPortAdapter {
    /// An adapter whose line reaches other computers as `config` says
    pub fn with_line(config: LineConfig) -> Self {
        super::upnp::want(config.forwarded_port());
        Self {
            line_config: config,
            ..Self::default()
        }
    }

    /// New settings for the line, see `Exchange::set_config()`
    pub fn set_line_config(&mut self, config: LineConfig) {
        super::upnp::want(config.forwarded_port());
        self.line.exchange.set_config(config.clone());
        self.line_config = config;
    }

    /// DTR, the adapter's wake-up line
    pub fn dtr(&mut self, high: bool) {
        if high && !self.awake {
            self.reply = Some(Reply::Unread);
        } else if !high {
            self.stream = None;
            self.tx_credit = 0;
            // The modem let go of the line
            self.line.exchange.hang_up();
            // A wake-up nobody looked at goes unanswered
            if self.reply == Some(Reply::Unread) {
                self.reply = None;
            }
        }
        self.awake = high;
    }

    /// The receiver went to DMA: the ID packet follows 1 ms on
    pub fn rx_dma(&mut self, now: Ticks, frequency: Ticks) {
        if self.reply == Some(Reply::Unread) {
            self.reply = Some(Reply::At(now + frequency / 1000));
        }
    }

    /// Whether the stream of the phone line runs
    pub fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// Whether the emulation has fallen behind the far end of a call and must catch up
    pub fn behind(&self) -> bool {
        self.stream.is_some() && self.line.exchange.behind()
    }

    /// The receiver came on: the stream goes on from the start of a frame
    pub fn rx_on(&mut self) {
        self.phase = self.phase.div_ceil(4) * 4 % 32000;
    }

    /// The driver polls RR0: the ID packet comes now
    pub fn rx_poll(&mut self, now: Ticks) {
        if self.awake && self.reply == Some(Reply::Unread) {
            self.reply = Some(Reply::At(now));
        }
    }

    /// A byte from the Mac
    pub fn tx(&mut self, val: u8, now: Ticks) {
        if self.stream.is_some() {
            self.stream_byte(val);
        } else if self.awake && val == 0xA5 {
            self.stream = Some(now);
            self.made_due = 0;
            self.rx_pending = 0;
            self.switches = Switches::default();
            self.tx_hold = 0;
            self.tx_pos = None;
            self.line = Line::new(self.line_config.clone());
        }
    }

    /// Whether the adapter's clock lets one more byte out of the Mac
    pub fn take_tx_credit(&mut self) -> bool {
        let ok = self.tx_credit > 0;
        self.tx_credit = self.tx_credit.saturating_sub(1);
        ok
    }

    /// Where in its sound frame the adapter's last tick fell, in bytes of the stream
    fn place_in_frame(&self) -> Option<u64> {
        let at = self.frame_at?;
        let period = i128::from(self.frame_period);
        if period == 0 {
            return None;
        }
        let into = (i128::from(self.last_tick) - i128::from(at)).rem_euclid(period);
        Some((into * i128::from(FRAME_BYTES) / period) as u64)
    }

    /// The PSC's DMA of the stream switched blocks, of the receiver or the transmitter. The
    /// adapter's clock has no tie to the frames, so the switches fall where the driver's DMA
    /// happened to start; once the stream settled, the adapter sends the bytes of a few frames
    /// at once to bring the receive switches to RX_SWITCH_AT, then gives the transmitter more
    /// or less of its clock, by the nearer way, to bring its switches to TX_SWITCH_AT.
    pub fn block_switch(&mut self, tx: bool) {
        if self.stream.is_none() {
            return;
        }
        let Some(at) = self.place_in_frame() else {
            return;
        };
        self.switches = match (self.switches, tx) {
            (Switches::Settling, false) => Switches::Counting {
                blocks: 1,
                last: at,
            },
            (Switches::Counting { blocks, last }, false) => {
                if blocks + 1 >= SWITCH_SETTLE && at.abs_diff(last) <= 4 {
                    self.rx_pending +=
                        ((at + FRAME_BYTES - RX_SWITCH_AT) % FRAME_BYTES) as u32 & !3;
                    Switches::RxMoved { blocks: 0 }
                } else {
                    Switches::Counting {
                        blocks: blocks + 1,
                        last: at,
                    }
                }
            }
            (Switches::RxMoved { blocks }, false) => Switches::RxMoved { blocks: blocks + 1 },
            (Switches::RxMoved { blocks }, true) if blocks >= 2 => {
                let d = ((at + FRAME_BYTES - TX_SWITCH_AT) % FRAME_BYTES) as u32;
                if d > FRAME_BYTES as u32 / 2 {
                    self.tx_hold += (FRAME_BYTES as u32 - d) & !3;
                } else {
                    self.tx_credit += d & !3;
                }
                Switches::Done
            }
            (s, _) => s,
        };
    }

    /// A sound frame of the Mac began: the stream runs on the sound clock
    pub fn frame(&mut self, now: Ticks) {
        if let Some(last) = self.frame_at {
            let p = now - last;
            // A frame that comes late (the sound engine stopped) doesn't set the period
            if self.frame_period == 0 || p < 2 * self.frame_period {
                self.frame_period = p;
            }
            self.frame_target += FRAME_BYTES;
        }
        self.frame_at = Some(now);
    }

    /// The bytes due by `now` from the frame clock, FRAME_PHASE bytes behind the frames
    fn frame_due(&self, now: Ticks) -> Option<u64> {
        let at = self.frame_at?;
        if self.frame_period == 0 {
            return None;
        }
        let shift = (u128::from(FRAME_PHASE) * self.frame_period as u128 / u128::from(FRAME_BYTES))
            as Ticks;
        let (base, since) = if now - at >= shift {
            (self.frame_target, now - at - shift)
        } else {
            (
                self.frame_target.saturating_sub(FRAME_BYTES),
                now - at + self.frame_period - shift,
            )
        };
        let into = (since as u128 * FRAME_BYTES as u128 / self.frame_period as u128) as u64;
        Some(base + into.min(FRAME_BYTES))
    }

    /// Passes the time: returns what the adapter sends. `rx_held` is what the receiver holds.
    pub fn tick(&mut self, now: Ticks, frequency: Ticks, rx_held: usize) -> Vec<u8> {
        self.last_tick = now;
        let mut out = Vec::new();
        if let Some(Reply::At(at)) = self.reply
            && now >= at
        {
            self.reply = None;
            out.extend_from_slice(&ID_PACKET);
        }
        let framed = self.frame_due(now);
        if let Some(next) = self.stream.as_mut() {
            let step = frequency / STREAM_RATE;
            let mut due = 0;
            if let Some(target) = framed {
                if self.made_due == 0 {
                    self.made_due = target.max(1);
                }
                due = target.saturating_sub(self.made_due) as u32;
                self.made_due += u64::from(due);
                *next = now;
            } else {
                while *next + step <= now {
                    *next += step;
                    due += 1;
                }
            }
            let max = if self.tx_pos.is_some() {
                TX_CREDIT_LATE
            } else {
                TX_CREDIT_MAX
            };
            let held = self.tx_hold.min(due);
            self.tx_hold -= held;
            self.tx_credit = (self.tx_credit + due - held).min(max);
            // The line: 4-byte frames at 8 kHz, the adapter's status word (all clear), then
            // the line's sample, 16-bit big-endian
            let room = RX_ROOM.saturating_sub(rx_held + out.len());
            self.rx_pending += due;
            let n = room.min(self.rx_pending as usize);
            self.rx_pending -= n as u32;
            for _ in 0..n {
                if self.phase.is_multiple_of(4) {
                    self.line.sample = self.line.next() as u16;
                }
                let w = self.line.sample;
                out.push(match self.phase % 4 {
                    2 => (w >> 8) as u8,
                    3 => w as u8,
                    _ => 0,
                });
                self.phase = (self.phase + 1) % 32000;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hears_dtmf_digits() {
        let mut line = Line::default();
        let mut t = 0;
        for d in "1234567890".chars() {
            let (r, c) = (0..16)
                .map(|i| (i / 4, i % 4))
                .find(|&(r, c)| Dtmf::KEYS[r][c] == d)
                .unwrap();
            for _ in 0..800 {
                line.heard(Line::tone(t, Dtmf::LOW[r], Dtmf::HIGH[c]));
                t += 1;
            }
            for _ in 0..800 {
                line.heard(0);
                t += 1;
            }
        }
        assert_eq!(line.dtmf.digits, "1234567890");
        assert_eq!(line.state, LineState::Dialling);
        // The dial tone isn't a digit
        let mut line = Line::default();
        for t in 0..8000 {
            line.heard(Line::tone(t, 350.0, 440.0));
        }
        assert!(line.dtmf.digits.is_empty());
    }

    /// A line that dialled reaches another through the exchange, and they hear each other
    #[test]
    fn a_call_through_the_exchange() {
        let ports = 47_390..47_392;
        let mut a = Line::default();
        let mut b = Line::default();
        a.exchange.ports = ports.clone();
        b.exchange.ports = ports;
        // B listens; A has dialled
        b.next_clean();
        a.state = LineState::Dialling;
        a.dtmf.since_digit = 4 * LINE_RATE;
        // Datagrams take a moment, even on this computer
        let pause = |i: u32| {
            if (i as usize).is_multiple_of(DATAGRAM_SAMPLES) {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        };
        for i in 0..LINE_RATE {
            a.next_clean();
            b.next_clean();
            pause(i);
        }
        assert_eq!(
            (a.state, b.state),
            (LineState::Connected, LineState::Connected)
        );
        // A talks: B hears it, LINE_DELAY on
        let mut heard = 0;
        for i in 0..LINE_RATE / 2 {
            a.heard(1000);
            a.next_clean();
            if b.next_clean() == 1000 {
                heard += 1;
            }
            pause(i);
        }
        assert!(heard > 2000, "{heard}");
        // A hangs up
        a.exchange.hang_up();
        for i in 0..LINE_RATE / 10 {
            b.next_clean();
            pause(i);
        }
        assert_eq!(b.state, LineState::Silent);
    }

    /// A number in the book reaches its line through the network socket, not the lines of the
    /// exchange
    #[test]
    fn a_call_through_the_phone_book() {
        let book = |number: &str, address: &str| PhoneBookEntry {
            number: number.into(),
            address: address.into(),
        };
        let mut a = Line::new(LineConfig {
            listen_port: None,
            book: vec![book("555-0199", "127.0.0.1:47395")],
        });
        let mut b = Line::new(LineConfig {
            listen_port: Some(47_395),
            book: vec![],
        });
        // A line of A's exchange, which must not be rung
        let mut c = Line::default();
        a.exchange.ports = 47_396..47_398;
        c.exchange.ports = 47_396..47_398;
        b.exchange.ports = 47_398..47_399;
        b.next_clean();
        c.next_clean();
        a.state = LineState::Dialling;
        a.dtmf.digits = "5550199".into();
        a.dtmf.since_digit = 4 * LINE_RATE;
        let pause = |i: u32| {
            if (i as usize).is_multiple_of(DATAGRAM_SAMPLES) {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        };
        for i in 0..LINE_RATE {
            a.next_clean();
            b.next_clean();
            c.next_clean();
            pause(i);
        }
        assert_eq!(
            (a.state, b.state, c.state),
            (
                LineState::Connected,
                LineState::Connected,
                LineState::DialTone
            )
        );
        assert!(a.exchange.peer_net && b.exchange.peer_net);
        let mut heard = 0;
        for i in 0..LINE_RATE / 2 {
            b.heard(-1000);
            b.next_clean();
            if a.next_clean() == -1000 {
                heard += 1;
            }
            pause(i);
        }
        assert!(heard > 2000, "{heard}");
        b.exchange.hang_up();
        for i in 0..LINE_RATE / 10 {
            a.next_clean();
            pause(i);
        }
        assert_eq!(a.state, LineState::Silent);
    }

    /// An on-hook line rings, bit 0 of its samples pulsing, and the call is put through when
    /// the Mac goes off-hook; on-hook again, it hangs up
    #[test]
    fn rings_till_answered() {
        let ports = 47_400..47_402;
        let mut a = Line::default();
        let mut b = Line::default();
        a.exchange.ports = ports.clone();
        b.exchange.ports = ports;
        b.control(CONTROL_WORD);
        assert_eq!(b.state, LineState::Idle);
        b.next_clean();
        a.state = LineState::Dialling;
        a.dtmf.since_digit = 4 * LINE_RATE;
        let pause = |i: u32| {
            if (i as usize).is_multiple_of(DATAGRAM_SAMPLES) {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        };
        let mut pulses = 0;
        let mut last = 0;
        for i in 0..LINE_RATE {
            a.next_clean();
            let bit = b.next() & 1;
            if bit == 1 && last == 0 {
                pulses += 1;
            }
            last = bit;
            pause(i);
        }
        assert_eq!(
            (a.state, b.state),
            (LineState::Ringback, LineState::Ringing)
        );
        // 40 a second, in the ring's first second
        assert!((35..=41).contains(&pulses), "{pulses}");
        // Off-hook: answered
        b.control(CONTROL_WORD | CONTROL_OFF_HOOK);
        for i in 0..LINE_RATE / 2 {
            a.next_clean();
            b.next_clean();
            pause(i);
        }
        assert_eq!(
            (a.state, b.state),
            (LineState::Connected, LineState::Connected)
        );
        // No ring bit on a call
        assert!((0..800).all(|_| b.next() & 1 == 0));
        // On-hook: hung up
        b.control(CONTROL_WORD);
        for i in 0..LINE_RATE / 10 {
            a.next_clean();
            b.next_clean();
            pause(i);
        }
        assert_eq!((a.state, b.state), (LineState::Silent, LineState::Idle));
    }

    /// A call that rings stops ringing when its caller gives up
    #[test]
    fn ringing_stops_when_the_caller_gives_up() {
        let ports = 47_402..47_404;
        let mut a = Line::default();
        let mut b = Line::default();
        a.exchange.ports = ports.clone();
        b.exchange.ports = ports;
        b.control(CONTROL_WORD);
        b.next_clean();
        a.state = LineState::Dialling;
        a.dtmf.since_digit = 4 * LINE_RATE;
        for i in 0..LINE_RATE / 2 {
            a.next_clean();
            b.next_clean();
            if (i as usize).is_multiple_of(DATAGRAM_SAMPLES) {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        }
        assert_eq!(b.state, LineState::Ringing);
        // A hangs up while it rings, its calls stop
        a.control(CONTROL_WORD);
        for _ in 0..10 * LINE_RATE {
            b.next_clean();
        }
        assert_eq!(b.state, LineState::Idle);
    }

    /// A listen port set while the modem's stream runs is taken at once
    #[test]
    fn listen_port_set_while_streaming() {
        let mut pod = GeoPortAdapter::default();
        pod.line.exchange.ports = 47_384..47_385;
        pod.dtr(true);
        pod.tx(0xA5, 0);
        assert!(pod.streaming());
        pod.line.exchange.ports = 47_384..47_385;
        for i in 1..=100 {
            pod.tick(i * FREQ / 1000, FREQ, 0);
        }
        assert!(pod.line.exchange.net.is_none());
        pod.set_line_config(LineConfig {
            listen_port: Some(47_389),
            book: vec![],
        });
        for i in 101..=200 {
            pod.tick(i * FREQ / 1000, FREQ, 0);
        }
        let port = pod
            .line
            .exchange
            .net
            .as_ref()
            .and_then(|s| s.as_ref())
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.port());
        assert_eq!(port, Some(47_389));
    }

    /// A modem that answers with no call put through yet doesn't dial: neither its answer
    /// tone nor V.21 signals are digits
    #[test]
    fn answer_signals_are_no_digits() {
        let mut line = Line::default();
        line.exchange.ports = 47_387..47_388;
        let mut t = 0u32;
        // ANSam, 2100 Hz, for a second
        for _ in 0..LINE_RATE {
            line.heard(Line::tone(t, 2100.0, 2100.0) / 2);
            t += 1;
        }
        // V.21 FSK on both channels, 300 bits a second, for two seconds
        let mut bits = 0x5A3Cu32;
        let mut phase = [0.0f64; 2];
        for i in 0..2 * LINE_RATE {
            if i % (LINE_RATE / 300) == 0 {
                bits = bits.rotate_left(1) ^ (bits >> 3);
            }
            let one = bits & 1 != 0;
            let f = [
                if one { 980.0 } else { 1180.0 },
                if one { 1650.0 } else { 1850.0 },
            ];
            let mut v = 0.0;
            for c in 0..2 {
                phase[c] += 2.0 * std::f64::consts::PI * f[c] / f64::from(LINE_RATE);
                v += phase[c].sin() * 4000.0;
            }
            line.heard(v as i16);
        }
        assert_eq!(line.dtmf.digits, "");
        assert_eq!(line.state, LineState::DialTone);
        // The V.21 signals alone, without an answer tone first, are no digits either
        let mut line = Line::default();
        line.exchange.ports = 47_387..47_388;
        for i in 0..2 * LINE_RATE {
            if i % (LINE_RATE / 300) == 0 {
                bits = bits.rotate_left(1) ^ (bits >> 3);
            }
            let f = if bits & 1 != 0 {
                [980.0, 1650.0]
            } else {
                [1180.0, 1850.0]
            };
            let v = Line::tone(i, f[0], f[1]);
            line.heard(v);
        }
        assert_eq!(line.dtmf.digits, "");
    }

    /// Dialling again on a line that still rings starts a new number
    #[test]
    fn dialling_again_while_it_rings() {
        let mut line = Line::default();
        line.exchange.ports = 47_386..47_387;
        let mut t = 0;
        let mut dial = |line: &mut Line, digits: &str| {
            for d in digits.chars() {
                let (r, c) = (0..16)
                    .map(|i| (i / 4, i % 4))
                    .find(|&(r, c)| Dtmf::KEYS[r][c] == d)
                    .unwrap();
                for _ in 0..800 {
                    line.heard(Line::tone(t, Dtmf::LOW[r], Dtmf::HIGH[c]));
                    t += 1;
                }
                for _ in 0..800 {
                    line.heard(0);
                    t += 1;
                }
            }
        };
        dial(&mut line, "123");
        line.dtmf.since_digit = 4 * LINE_RATE;
        line.next_clean();
        assert_eq!(line.state, LineState::Ringback);
        dial(&mut line, "456");
        assert_eq!(line.state, LineState::Dialling);
        assert_eq!(line.dtmf.digits, "456");
    }

    /// Calls from other computers get through from the book's addresses only
    #[test]
    fn calls_from_the_book_only() {
        let ex = Exchange::new(LineConfig {
            listen_port: None,
            book: vec![PhoneBookEntry {
                number: "1".into(),
                address: "192.0.2.7:47360".into(),
            }],
        });
        // The book is looked up on a thread
        for _ in 0..100 {
            if !ex.resolved.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ex.admits("192.0.2.7:5000".parse().unwrap()));
        assert!(ex.admits("127.0.0.1:47361".parse().unwrap()));
        assert!(!ex.admits("198.51.100.1:47360".parse().unwrap()));
    }

    /// Datagrams lost on the way leave silence in their place; one that comes late is dropped
    #[test]
    fn lost_datagrams_leave_silence() {
        let peer: SocketAddr = "192.0.2.7:47360".parse().unwrap();
        let mut ex = Exchange::default();
        ex.connect(peer, true);
        let audio = |seq: u32, v: i16| {
            let mut msg = MAGIC.to_vec();
            msg.push(MSG_AUDIO);
            msg.extend_from_slice(&seq.to_le_bytes());
            for _ in 0..DATAGRAM_SAMPLES {
                msg.extend_from_slice(&v.to_le_bytes());
            }
            msg
        };
        ex.datagram(&audio(0, 5), peer, true);
        ex.datagram(&audio(3, 7), peer, true);
        ex.datagram(&audio(1, 6), peer, true);
        assert_eq!(ex.lost, 2);
        let got: Vec<i16> = ex.inbox.iter().copied().collect();
        assert_eq!(got.len(), 4 * DATAGRAM_SAMPLES);
        assert!(got[..DATAGRAM_SAMPLES].iter().all(|&v| v == 5));
        assert!(
            got[DATAGRAM_SAMPLES..3 * DATAGRAM_SAMPLES]
                .iter()
                .all(|&v| v == 0)
        );
        assert!(got[3 * DATAGRAM_SAMPLES..].iter().all(|&v| v == 7));
        // Audio from anywhere else is no part of the call
        ex.datagram(&audio(4, 9), "192.0.2.8:47360".parse().unwrap(), true);
        assert_eq!(ex.inbox.len(), 4 * DATAGRAM_SAMPLES);
    }

    /// A datagram carries the samples of the two before it: two lost in a row are made up
    /// from the next, exactly
    #[test]
    fn lost_datagrams_made_up_from_the_next() {
        let peer: SocketAddr = "192.0.2.7:47360".parse().unwrap();
        let mut tx = Exchange::default();
        tx.connect(peer, true);
        // What `put` would send: catch the payloads instead
        let mut sent = vec![];
        for d in 0..6i16 {
            for _ in 0..DATAGRAM_SAMPLES {
                tx.outbox.push(d * 100);
            }
            let own = std::mem::take(&mut tx.outbox);
            let mut msg = MAGIC.to_vec();
            msg.push(MSG_AUDIO);
            msg.extend_from_slice(&tx.tx_seq.to_le_bytes());
            for v in std::iter::once(&own).chain(&tx.sent).flatten() {
                msg.extend_from_slice(&v.to_le_bytes());
            }
            tx.sent.push_front(own);
            tx.sent.truncate(REDUNDANCY);
            tx.tx_seq += 1;
            sent.push(msg);
        }
        let mut rx = Exchange::default();
        rx.connect(peer, true);
        // 2 and 3 are lost
        for (i, msg) in sent.iter().enumerate() {
            if i != 2 && i != 3 {
                rx.datagram(msg, peer, true);
            }
        }
        assert_eq!(rx.lost, 0);
        let got: Vec<i16> = rx.inbox.iter().copied().collect();
        let want: Vec<i16> = (0..6i16)
            .flat_map(|d| std::iter::repeat_n(d * 100, DATAGRAM_SAMPLES))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn phone_book_numbers_and_addresses() {
        let config = LineConfig {
            listen_port: None,
            book: vec![PhoneBookEntry {
                number: "(555) 012-34".into(),
                address: "example.org:47360".into(),
            }],
        };
        assert!(config.lookup("55501234").is_some());
        assert!(config.lookup("5550123").is_none());
        assert!(config.lookup("").is_none());
        assert!(LineConfig::check_address("example.org:47360").is_ok());
        assert!(LineConfig::check_address("192.0.2.7:1").is_ok());
        assert!(LineConfig::check_address("example.org").is_err());
        assert!(LineConfig::check_address(":47360").is_err());
        assert!(LineConfig::check_address("example.org:0").is_err());
        assert!(LineConfig::check_address("example.org:70000").is_err());
    }

    const FREQ: Ticks = 3_686_400;

    #[test]
    fn id_packet_checksum() {
        assert_eq!(ID_PACKET, [0xA5, 0x5A, 0x00, 0x01, 0x00, 0x04, 0x04]);
    }

    #[test]
    fn answers_dtr_when_the_driver_reads() {
        let mut pod = GeoPortAdapter::default();
        assert!(pod.tick(0, FREQ, 0).is_empty());
        pod.dtr(true);
        // Not before the driver looks
        assert!(pod.tick(1000, FREQ, 0).is_empty());
        pod.rx_dma(1000, FREQ);
        assert!(pod.tick(1001, FREQ, 0).is_empty());
        assert_eq!(pod.tick(1000 + FREQ / 1000, FREQ, 0), ID_PACKET);
        // Once
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
    }

    #[test]
    fn polled_reply_and_no_reply_unread() {
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(5);
        assert_eq!(pod.tick(5, FREQ, 0), ID_PACKET);
        pod.dtr(false);
        pod.dtr(true);
        pod.dtr(false);
        pod.rx_poll(10);
        pod.rx_dma(10, FREQ);
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
    }

    #[test]
    fn stream_runs_from_a5_until_dtr_falls() {
        let mut pod = GeoPortAdapter::default();
        pod.tx(0xA5, 0);
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        let step = FREQ / STREAM_RATE;
        assert_eq!(pod.tick(step * 4, FREQ, 0).len(), 4);
        assert!(pod.take_tx_credit());
        // The receiver is full: the adapter waits
        assert!(pod.tick(step * 8, FREQ, RX_ROOM).is_empty());
        pod.dtr(false);
        assert!(!pod.take_tx_credit());
        assert!(pod.tick(step * 100, FREQ, 0).is_empty());
    }

    /// On the sound clock, a frame of the Mac's sound brings 80 4-byte frames of the line
    #[test]
    fn stream_runs_on_the_sound_frames() {
        const P: Ticks = FREQ / 100;
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        let mut per_frame = vec![];
        for f in 0..4 {
            pod.frame(f * P);
            let mut n = 0;
            for k in 1..=64 {
                n += pod.tick(f * P + k * P / 64, FREQ, 0).len();
            }
            per_frame.push(n);
        }
        assert_eq!(&per_frame[2..], [FRAME_BYTES as usize; 2]);
    }

    /// Once the stream settled, the DMA's block switches move to their places in the frames
    #[test]
    fn block_switches_move_clear_of_the_dsp() {
        const P: Ticks = FREQ / 100;
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        pod.frame(0);
        pod.frame(P);
        let at = |b: u64| P + (b * P).div_ceil(FRAME_BYTES);
        // The receiver's blocks switch 36 bytes into the frames, where the DSP reads
        pod.tick(at(36), FREQ, RX_ROOM);
        for _ in 1..SWITCH_SETTLE {
            pod.block_switch(false);
        }
        let before = pod.rx_pending;
        pod.block_switch(false);
        assert_eq!(
            pod.rx_pending - before,
            36 + FRAME_BYTES as u32 - RX_SWITCH_AT as u32
        );
        // The transmitter's, 255 bytes in: the adapter holds 64 bytes of its clock back
        pod.block_switch(false);
        pod.block_switch(false);
        pod.tick(at(255), FREQ, RX_ROOM);
        pod.block_switch(true);
        assert_eq!(pod.tx_hold, 64);
        assert_eq!(pod.switches, Switches::Done);
        pod.tick(at(255) + 80 * FREQ / STREAM_RATE, FREQ, RX_ROOM);
        assert_eq!(pod.tx_hold, 0);
    }
}
