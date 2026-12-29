//! X11 selection transactions. Completion is a heuristic: a text property was
//! delivered to a requestor with the focused window's X11 client resource base.
//! Clipboard managers use another client and cannot acknowledge delivery.
//! Clients using a separate clipboard connection conservatively time out.
//! A toolkit destination (GTK4 Ghostty) queries TARGETS right after the claim
//! and treats the clipboard as empty until answered, so Ctrl+V waits until the
//! window has caught up
//! (`await_destination_formats`, issue #3133).
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    SelectionNotifyEvent, SelectionRequestEvent, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

#[derive(Clone)]
pub(crate) struct Property {
    type_: Atom,
    format: u8,
    data: Vec<u8>,
}

pub(crate) type Contents = BTreeMap<Atom, Property>;

pub(crate) struct PasteSelection {
    conn: RustConnection,
    window: u32,
    selection: Atom,
    targets: Atom,
    incr: Atom,
    contents: Contents,
}

/// Ask on the kept connection. One that failed (X closed it or was restarted)
/// never works again, and without a focus every dictation is only copied, so
/// connect anew once.
fn query_focus(connection: &mut Option<(String, RustConnection)>, display: String) -> Option<u32> {
    for _ in 0..2 {
        if connection
            .as_ref()
            .is_none_or(|(current, _)| *current != display)
        {
            let (conn, _) = x11rb::connect(Some(&display)).ok()?;
            *connection = Some((display.clone(), conn));
        }
        let (_, conn) = connection.as_ref()?;
        if let Some(reply) = conn.get_input_focus().ok().and_then(|c| c.reply().ok()) {
            return (reply.focus > 1).then_some(reply.focus);
        }
        *connection = None;
    }
    None
}

/// Bound the engine's synchronous stop action even if X11 is unresponsive.
/// One reusable worker owns the connection; callers fail closed after 8 ms.
pub fn focused_window() -> Option<u32> {
    use std::sync::{mpsc, OnceLock};
    type Request = (String, mpsc::SyncSender<Option<u32>>);
    static WORKER: OnceLock<mpsc::SyncSender<Request>> = OnceLock::new();
    let display = std::env::var("DISPLAY").ok()?;
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        std::thread::spawn(move || {
            let mut connection: Option<(String, RustConnection)> = None;
            for (display, reply) in rx {
                let _ = reply.try_send(query_focus(&mut connection, display));
            }
        });
        tx
    });
    let (tx, rx) = mpsc::sync_channel(1);
    worker.try_send((display, tx)).ok()?;
    rx.recv_timeout(Duration::from_millis(8)).ok().flatten()
}

/// The `_NET_WM_PING` of a window that lists it in `WM_PROTOCOLS`.
struct Ping {
    window: u32,
    root: u32,
    protocols: Atom,
    ping: Atom,
}

impl Ping {
    fn new(conn: &RustConnection, window: u32) -> Result<Option<Self>> {
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        let protocols = conn.intern_atom(false, b"WM_PROTOCOLS")?.reply()?.atom;
        let ping = conn.intern_atom(false, b"_NET_WM_PING")?.reply()?.atom;
        let listed = conn
            .get_property(false, window, protocols, AtomEnum::ATOM, 0, 64)?
            .reply()?;
        if !listed
            .value32()
            .is_some_and(|mut all| all.any(|a| a == ping))
        {
            return Ok(None);
        }
        // The window sends its answer to the root window.
        let root = conn.query_tree(window)?.reply()?.root;
        let events = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        conn.change_window_attributes(root, &events)?.check()?;
        Ok(Some(Self {
            window,
            root,
            protocols,
            ping,
        }))
    }

    /// `number` travels in the timestamp, which the answer repeats.
    fn send(&self, conn: &RustConnection, number: u32) -> Result<()> {
        let data = [self.ping, number, self.window, 0, 0];
        let event = ClientMessageEvent::new(32, self.window, self.protocols, data);
        conn.send_event(false, self.window, EventMask::NO_EVENT, event)?
            .check()?;
        Ok(())
    }

    fn answers(&self, event: &ClientMessageEvent, number: u32) -> bool {
        event.window == self.root
            && event.type_ == self.protocols
            && event.format == 32
            && event.data.as_data32()[..3] == [self.ping, number, self.window]
    }
}

impl PasteSelection {
    pub(crate) fn window(&self) -> u32 {
        self.window
    }

    pub(crate) fn new(text: &str) -> Result<Self> {
        Self::connect(text, None)
    }

    fn connect(text: &str, display: Option<&str>) -> Result<Self> {
        let (conn, screen) = x11rb::connect(display).context("opening paste selection")?;
        if text.len() + 64 > conn.maximum_request_bytes() {
            bail!("dictation exceeds X11 single-property paste limit");
        }
        let window = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            conn.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        let atom =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        let selection = atom(b"CLIPBOARD")?;
        let targets = atom(b"TARGETS")?;
        let incr = atom(b"INCR")?;
        let utf8 = atom(b"UTF8_STRING")?;
        let mut contents = Contents::new();
        for target in [
            utf8,
            atom(b"text/plain;charset=utf-8")?,
            atom(b"text/plain")?,
        ] {
            contents.insert(
                target,
                Property {
                    type_: target,
                    format: 8,
                    data: text.as_bytes().to_vec(),
                },
            );
        }
        // ICCCM STRING is ISO-8859-1. Do not advertise a lossy conversion.
        if text.chars().all(|c| u32::from(c) <= 255) {
            contents.insert(
                AtomEnum::STRING.into(),
                Property {
                    type_: AtomEnum::STRING.into(),
                    format: 8,
                    data: text.chars().map(|c| c as u8).collect(),
                },
            );
        }
        contents.insert(
            atom(b"TEXT")?,
            Property {
                type_: utf8,
                format: 8,
                data: text.as_bytes().to_vec(),
            },
        );
        Ok(Self {
            conn,
            window,
            selection,
            targets,
            incr,
            contents,
        })
    }

    pub(crate) fn owner(&self) -> Result<u32> {
        Ok(self
            .conn
            .get_selection_owner(self.selection)?
            .reply()?
            .owner)
    }

    fn read_target(&self, target: Atom) -> Result<Option<Property>> {
        let property = self
            .conn
            .intern_atom(false, b"DICTATE_SNAPSHOT")?
            .reply()?
            .atom;
        self.conn.delete_property(self.window, property)?.check()?;
        self.conn
            .convert_selection(self.window, self.selection, target, property, CURRENT_TIME)?
            .check()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if Instant::now() >= deadline {
                bail!("clipboard snapshot timed out");
            }
            match self.conn.poll_for_event()? {
                Some(Event::SelectionNotify(event))
                    if event.requestor == self.window && event.target == target =>
                {
                    if event.property == NONE {
                        // Some owners advertise aliases they cannot serve.
                        // There is no payload to preserve for a refused target.
                        return Ok(None);
                    }
                    let reply = self
                        .conn
                        .get_property(true, self.window, property, AtomEnum::ANY, 0, u32::MAX)?
                        .reply()?;
                    // INCR/MULTIPLE/TIMESTAMP are protocols, not reusable data.
                    // Fail before claiming or sending keys if a payload cannot
                    // be preserved in a single property; never silently drop it.
                    if reply.type_ == self.incr
                        || reply.bytes_after != 0
                        || !matches!(reply.format, 8 | 16 | 32)
                    {
                        bail!("clipboard target requires unsupported incremental transfer");
                    }
                    if reply.value.len() + 64 > self.conn.maximum_request_bytes() {
                        bail!("clipboard target exceeds restore limit");
                    }
                    return Ok(Some(Property {
                        type_: reply.type_,
                        format: reply.format,
                        data: reply.value,
                    }));
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    pub(crate) fn snapshot(&self) -> Result<(u32, Contents)> {
        let owner = self.owner()?;
        if owner == NONE {
            return Ok((owner, Contents::new()));
        }
        let advertised = self
            .read_target(self.targets)?
            .ok_or_else(|| anyhow!("clipboard TARGETS refused"))?;
        if advertised.type_ != u32::from(AtomEnum::ATOM) || advertised.format != 32 {
            bail!("invalid clipboard TARGETS");
        }
        let mut saved = Contents::new();
        for bytes in advertised.data.chunks_exact(4) {
            let target = u32::from_ne_bytes(bytes.try_into()?);
            let name = self.conn.get_atom_name(target)?.reply()?.name;
            if matches!(
                name.as_slice(),
                b"TARGETS"
                    | b"MULTIPLE"
                    | b"TIMESTAMP"
                    | b"SAVE_TARGETS"
                    | b"DELETE"
                    | b"INSERT_SELECTION"
                    | b"INSERT_PROPERTY"
            ) {
                continue;
            }
            if let Some(value) = self.read_target(target)? {
                saved.insert(target, value);
            }
        }
        if self.owner()? != owner {
            bail!("clipboard changed during snapshot");
        }
        Ok((owner, saved))
    }

    /// Check the snapshot's owner and claim atomically relative to other X11
    /// clients. No other connection is used while the server is grabbed.
    pub(crate) fn claim(&self, prior_owner: u32) -> Result<()> {
        self.conn.grab_server()?.check()?;
        let result = (|| {
            if self.owner()? != prior_owner {
                bail!("clipboard changed before paste");
            }
            self.conn
                .set_selection_owner(self.window, self.selection, CURRENT_TIME)?
                .check()?;
            Ok(())
        })();
        self.conn.ungrab_server()?.check()?;
        result
    }

    pub(crate) fn focus(&self) -> Result<Option<u32>> {
        let focus = self.conn.get_input_focus()?.reply()?.focus;
        Ok((focus > 1).then_some(focus))
    }

    /// Send Ctrl+V on the same connection under the server grab, so a
    /// queued focus change cannot land between validation and key delivery.
    pub(crate) fn send_paste(&self, destination: u32) -> Result<bool> {
        self.await_destination_formats(destination)?;
        self.send_chord(destination, 0x76)
    }

    /// How long to wait for a destination that cannot answer a ping to learn
    /// what the clipboard offers before sending Ctrl+V.
    const FORMATS_GRACE: Duration = Duration::from_millis(200);
    /// Let the toolkit's main loop consume a TARGETS reply before the key.
    const FORMATS_SETTLE: Duration = Duration::from_millis(40);
    /// How long a window may be busy before we give up without sending a key.
    const PING_PATIENCE: Duration = Duration::from_secs(5);

    /// A GTK4 client (Ghostty) learns the new owner's formats through a TARGETS
    /// request after the claim. When Ctrl+V comes before the answer, its paste
    /// action sees no text and forwards a raw 0x16 to the pty (issue #3133).
    ///
    /// A busy window asks late, so a fixed wait loses the dictation. A window
    /// answers a _NET_WM_PING only after everything that came before it: ping
    /// after the claim, again after each reply, and send the key when the last
    /// ping is answered. A window that knows no ping gets the key after
    /// `FORMATS_GRACE`. The serving rules and the no-retry policy are unchanged.
    pub(crate) fn await_destination_formats(&self, destination: u32) -> Result<()> {
        let ping = Ping::new(&self.conn, destination)?;
        let mut deadline = Instant::now() + Self::FORMATS_GRACE;
        let mut sent = 0;
        if let Some(ping) = &ping {
            deadline = Instant::now() + Self::PING_PATIENCE;
            sent = 1;
            ping.send(&self.conn, sent)?;
        }
        while Instant::now() < deadline {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionRequest(request)) if request.selection == self.selection => {
                    if !self.same_client(request.requestor, destination) {
                        self.refuse(request)?;
                        continue;
                    }
                    let is_targets = request.target == self.targets;
                    self.serve_guarded(request, destination)?;
                    if let Some(ping) = &ping {
                        sent += 1;
                        ping.send(&self.conn, sent)?;
                        continue;
                    }
                    if is_targets {
                        std::thread::sleep(Self::FORMATS_SETTLE);
                    }
                    return Ok(());
                }
                Some(Event::ClientMessage(event))
                    if ping.as_ref().is_some_and(|ping| ping.answers(&event, sent)) =>
                {
                    // More than one ping: it asked, and has the reply now.
                    if sent > 1 {
                        std::thread::sleep(Self::FORMATS_SETTLE);
                    }
                    return Ok(());
                }
                Some(Event::SelectionClear(_)) => bail!("paste selection ownership lost"),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        if ping.is_some() {
            bail!("Dictation copied: the window does not respond");
        }
        Ok(())
    }

    pub(crate) fn send_copy(&self, destination: u32) -> Result<bool> {
        self.send_chord(destination, 0x63)
    }

    fn send_chord(&self, destination: u32, symbol: u32) -> Result<bool> {
        use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let setup = self.conn.setup();
        let mapping = self
            .conn
            .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)?
            .reply()?;
        let keycode = |keysym| -> Result<u8> {
            mapping
                .keysyms
                .chunks(usize::from(mapping.keysyms_per_keycode))
                .position(|syms| syms.contains(&keysym))
                .map(|index| setup.min_keycode + index as u8)
                .ok_or_else(|| anyhow!("paste key unavailable"))
        };
        let ctrl = keycode(0xffe3)?;
        let v = keycode(symbol)?;
        self.conn.grab_server()?.check()?;
        let result = (|| {
            if self.focus()? != Some(destination) {
                return Ok(false);
            }
            self.conn
                .xtest_fake_input(KEY_PRESS_EVENT, ctrl, CURRENT_TIME, NONE, 0, 0, 0)?
                .check()?;
            let click = (|| -> Result<()> {
                self.conn
                    .xtest_fake_input(KEY_PRESS_EVENT, v, CURRENT_TIME, NONE, 0, 0, 0)?
                    .check()?;
                self.conn
                    .xtest_fake_input(KEY_RELEASE_EVENT, v, CURRENT_TIME, NONE, 0, 0, 0)?
                    .check()?;
                Ok(())
            })();
            let release = self
                .conn
                .xtest_fake_input(KEY_RELEASE_EVENT, ctrl, CURRENT_TIME, NONE, 0, 0, 0)?
                .check();
            click?;
            release?;
            Ok(true)
        })();
        self.conn.ungrab_server()?.check()?;
        result
    }

    fn serve(&self, request: SelectionRequestEvent) -> Result<bool> {
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let accepted = if request.target == self.targets {
            let mut targets: Vec<_> = self.contents.keys().copied().collect();
            targets.push(self.targets);
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    AtomEnum::ATOM,
                    &targets,
                )?
                .check()?;
            true
        } else if let Some(value) = self.contents.get(&request.target) {
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    value.type_,
                    value.format,
                    (value.data.len() / usize::from(value.format / 8)) as u32,
                    &value.data,
                )?
                .check()?;
            true
        } else {
            false
        };
        self.conn
            .send_event(
                false,
                request.requestor,
                EventMask::NO_EVENT,
                SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: if accepted { property } else { NONE },
                },
            )?
            .check()?;
        Ok(accepted && request.target != self.targets)
    }

    fn same_client(&self, requestor: u32, destination: u32) -> bool {
        let mask = !self.conn.setup().resource_id_mask;
        requestor & mask == destination & mask
    }

    fn refuse(&self, request: SelectionRequestEvent) -> Result<()> {
        self.conn
            .send_event(
                false,
                request.requestor,
                EventMask::NO_EVENT,
                SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: NONE,
                },
            )?
            .check()?;
        Ok(())
    }

    /// Validate ownership and focus, then answer, all under one server grab.
    fn serve_guarded(&self, request: SelectionRequestEvent, destination: u32) -> Result<bool> {
        self.conn.grab_server()?.check()?;
        let delivered = (|| {
            if self.owner()? != self.window {
                self.refuse(request)?;
                bail!("paste selection ownership lost");
            }
            if self.focus()? != Some(destination) {
                self.refuse(request)?;
                bail!("destination changed before paste transfer");
            }
            self.serve(request)
        })();
        self.conn.ungrab_server()?.check()?;
        delivered
    }

    /// One transfer path for dictation and EDIT. Only the destination's client
    /// receives the payload. Validate focus and deliver under the same grab.
    pub(crate) fn transfer_to(&self, destination: u32) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionRequest(request)) if request.selection == self.selection => {
                    if !self.same_client(request.requestor, destination) {
                        self.refuse(request)?;
                        continue;
                    }
                    if self.serve_guarded(request, destination)? {
                        return Ok(());
                    }
                }
                Some(Event::SelectionClear(_)) => bail!("paste selection ownership lost"),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        Err(anyhow!("paste unconfirmed; no typing retry"))
    }

    /// How long the destination may still ask after the first delivery.
    const LATE_READS: Duration = Duration::from_secs(1);

    /// The first delivery need not be the paste: Chrome looks at the text some
    /// 10 ms before it reads what it pastes, and got the restored clipboard.
    /// Go on offering the dictation for a while; a new copy ends it.
    pub(crate) fn serve_late_reads(&self, destination: u32) -> Result<()> {
        let deadline = Instant::now() + Self::LATE_READS;
        while Instant::now() < deadline {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionRequest(request)) if request.selection == self.selection => {
                    if self.same_client(request.requestor, destination) {
                        self.serve(request)?;
                    } else {
                        self.refuse(request)?;
                    }
                }
                Some(Event::SelectionClear(_)) => return Ok(()),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        Ok(())
    }

    /// Copy intentionally hands ownership to the destination. Reclaim only
    /// the observed copy owner (or our marker), atomically; another copy wins.
    pub(crate) fn restore_after_copy(
        &mut self,
        saved: Contents,
        copied_owner: Option<u32>,
    ) -> Result<()> {
        self.conn.grab_server()?.check()?;
        let result = (|| {
            let owner = self.owner()?;
            if owner == self.window || (owner != NONE && Some(owner) == copied_owner) {
                self.contents = saved;
                self.conn
                    .set_selection_owner(
                        if self.contents.is_empty() {
                            NONE
                        } else {
                            self.window
                        },
                        self.selection,
                        CURRENT_TIME,
                    )?
                    .check()?;
            }
            Ok(())
        })();
        self.conn.ungrab_server()?.check()?;
        result
    }

    /// Restore by changing the served contents, not by claiming a new owner.
    /// A concurrent copy wins automatically. Empty selections are relinquished
    /// only under a server grab with an ownership check.
    pub(crate) fn restore(&mut self, saved: Contents) -> Result<()> {
        self.conn.grab_server()?.check()?;
        let result = (|| {
            if self.owner()? == self.window {
                self.contents = saved;
                if self.contents.is_empty() {
                    self.conn
                        .set_selection_owner(NONE, self.selection, CURRENT_TIME)?
                        .check()?;
                }
            }
            Ok(())
        })();
        self.conn.ungrab_server()?.check()?;
        result
    }

    /// Keep the current payload alive for delayed requests and future manual
    /// pastes. The server sends SelectionClear on the next copy/transaction.
    pub(crate) fn retain(self) {
        self.retain_inner(None);
    }

    /// An unconfirmed EDIT restores the original clipboard for other clients,
    /// but refuses the destination's queued paste so old content cannot replace
    /// its selection. That conservative refusal lasts until the next copy.
    pub(crate) fn retain_aborted_edit(self, destination: u32) {
        self.retain_inner(Some(destination));
    }

    fn retain_inner(self, blocked_client: Option<u32>) {
        std::thread::spawn(move || {
            while let Ok(event) = self.conn.wait_for_event() {
                match event {
                    Event::SelectionRequest(request) if request.selection == self.selection => {
                        if blocked_client
                            .is_some_and(|window| self.same_client(request.requestor, window))
                        {
                            let _ = self.refuse(request);
                        } else {
                            let _ = self.serve(request);
                        }
                    }
                    // Ctrl+C temporarily hands ownership to the app. A
                    // SelectionClear queued before guarded restoration is stale.
                    Event::SelectionClear(_) if self.owner().ok() != Some(self.window) => break,
                    _ => {}
                }
            }
        });
    }
}

#[cfg(all(test, feature = "x11-tests"))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;

    struct Server {
        child: Child,
        display: String,
    }
    impl Server {
        fn start() -> Self {
            let mut child = Command::new("Xvfb")
                .args([
                    "-displayfd",
                    "1",
                    "-screen",
                    "0",
                    "800x600x24",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("private Xvfb required");
            let mut number = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut number)
                .unwrap();
            assert!(
                !number.trim().is_empty(),
                "Xvfb did not allocate a private display"
            );
            Self {
                child,
                display: format!(":{}", number.trim()),
            }
        }
        fn client(&self) -> (Arc<RustConnection>, u32) {
            let (conn, screen) = x11rb::connect(Some(&self.display)).unwrap();
            let window = conn.generate_id().unwrap();
            conn.create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                conn.setup().roots[screen].root,
                0,
                0,
                20,
                20,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
            (Arc::new(conn), window)
        }
        fn paste(&self, text: &str) -> PasteSelection {
            PasteSelection::connect(text, Some(&self.display)).unwrap()
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    fn atom(conn: &RustConnection, name: &[u8]) -> Atom {
        conn.intern_atom(false, name).unwrap().reply().unwrap().atom
    }
    fn request(conn: &RustConnection, window: u32, target: Atom, legacy: bool) -> Property {
        let property = if legacy {
            NONE
        } else {
            atom(conn, b"TEST_RESULT")
        };
        conn.convert_selection(
            window,
            atom(conn, b"CLIPBOARD"),
            target,
            property,
            CURRENT_TIME,
        )
        .unwrap()
        .check()
        .unwrap();
        loop {
            if let Event::SelectionNotify(event) = conn.wait_for_event().unwrap() {
                assert_ne!(event.property, NONE, "target accepted");
                let reply = conn
                    .get_property(true, window, event.property, AtomEnum::ANY, 0, u32::MAX)
                    .unwrap()
                    .reply()
                    .unwrap();
                return Property {
                    type_: reply.type_,
                    format: reply.format,
                    data: reply.value,
                };
            }
        }
    }
    fn refused_request(conn: &RustConnection, window: u32, target: Atom) {
        conn.convert_selection(
            window,
            atom(conn, b"CLIPBOARD"),
            target,
            atom(conn, b"TEST_RESULT"),
            CURRENT_TIME,
        )
        .unwrap()
        .check()
        .unwrap();
        loop {
            if let Event::SelectionNotify(event) = conn.wait_for_event().unwrap() {
                assert_eq!(event.property, NONE, "request must receive no payload");
                break;
            }
        }
    }

    fn focus(conn: &RustConnection, window: u32) {
        use x11rb::protocol::xproto::InputFocus;
        conn.map_window(window).unwrap().check().unwrap();
        conn.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
    }

    #[test]
    fn focus_is_found_again_after_the_connection_was_lost() {
        let server = Server::start();
        let (other, window) = server.client();
        focus(&other, window);
        let mut connection = None;
        let display = || server.display.clone();
        assert_eq!(query_focus(&mut connection, display()), Some(window));
        // Anything that this client owns names it in KillClient.
        let (_, conn) = connection.as_ref().unwrap();
        let theirs = conn.generate_id().unwrap();
        conn.create_pixmap(1, theirs, window, 1, 1)
            .unwrap()
            .check()
            .unwrap();
        other.kill_client(theirs).unwrap().check().unwrap();
        assert_eq!(query_focus(&mut connection, display()), Some(window));
    }

    #[test]
    fn clipboard_manager_cannot_acknowledge_destination_consumption() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        let (manager, manager_window) = server.client();
        let paste = server.paste("synthetic dictation");
        focus(&destination, dest_window);
        paste.claim(NONE).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let transfer = std::thread::spawn(move || {
            let result = paste.transfer_to(dest_window);
            done_tx.send(result.is_ok()).unwrap();
            (paste, result)
        });
        let utf8 = atom(&manager, b"UTF8_STRING");
        refused_request(&manager, manager_window, utf8);
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "manager must not finish paste"
        );
        // A separate requestor window on the destination's client is valid.
        assert_eq!(
            request(&destination, dest_window, utf8, false).data,
            b"synthetic dictation"
        );
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(transfer.join().unwrap().1.is_ok());
    }

    #[test]
    fn transfer_rechecks_focus_before_delivering_any_payload() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        let (other, other_window) = server.client();
        focus(&destination, dest_window);
        let paste = server.paste("private replacement");
        paste.claim(NONE).unwrap();
        focus(&other, other_window);
        let transfer = std::thread::spawn(move || paste.transfer_to(dest_window));
        refused_request(
            &destination,
            dest_window,
            atom(&destination, b"UTF8_STRING"),
        );
        assert!(transfer.join().unwrap().is_err());
    }

    #[test]
    fn aborted_edit_refuses_late_paste_but_preserves_raw_clipboard_for_other_clients() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        let (manager, manager_window) = server.client();
        let original = server.paste("original clipboard");
        original.claim(NONE).unwrap();
        original.retain();
        let mut edit = server.paste("unconfirmed replacement");
        let (owner, saved) = edit.snapshot().unwrap();
        edit.claim(owner).unwrap();
        edit.restore(saved).unwrap();
        edit.retain_aborted_edit(dest_window);
        refused_request(
            &destination,
            dest_window,
            atom(&destination, b"UTF8_STRING"),
        );
        assert_eq!(
            request(
                &manager,
                manager_window,
                atom(&manager, b"UTF8_STRING"),
                false
            )
            .data,
            b"original clipboard"
        );
    }

    #[test]
    fn copy_restoration_does_not_overwrite_another_clients_copy() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        let (other, other_window) = server.client();
        let mut marker = server.paste("");
        marker.claim(NONE).unwrap();
        other
            .set_selection_owner(other_window, marker.selection, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        marker
            .restore_after_copy(Contents::new(), Some(dest_window))
            .unwrap();
        assert_eq!(marker.owner().unwrap(), other_window);
        drop(destination);
    }

    #[test]
    fn copy_restoration_preserves_a_new_owner_on_the_same_app_client() {
        let server = Server::start();
        let (app, copied_owner) = server.client();
        let new_owner = app.generate_id().unwrap();
        app.create_window(
            COPY_DEPTH_FROM_PARENT,
            new_owner,
            app.setup().roots[0].root,
            0,
            0,
            20,
            20,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        let mut marker = server.paste("");
        marker.claim(NONE).unwrap();
        app.set_selection_owner(new_owner, marker.selection, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        marker
            .restore_after_copy(Contents::new(), Some(copied_owner))
            .unwrap();
        assert_eq!(marker.owner().unwrap(), new_owner);
    }

    #[test]
    fn concurrent_copy_wins_over_restore_and_snapshot_claim() {
        let server = Server::start();
        let (other, other_window) = server.client();
        let mut paste = server.paste("dictation");
        paste.claim(NONE).unwrap();
        other
            .set_selection_owner(other_window, paste.selection, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert!(
            paste.transfer_to(other_window).is_err(),
            "SelectionClear ends an unconfirmed transfer"
        );
        paste.restore(Contents::new()).unwrap();
        assert_eq!(
            paste.owner().unwrap(),
            other_window,
            "restore must not overwrite concurrent copy"
        );
        assert!(
            paste.claim(NONE).is_err(),
            "snapshot-to-claim race must not overwrite concurrent copy"
        );
        assert_eq!(paste.owner().unwrap(), other_window);
    }

    #[test]
    fn timed_out_paste_keeps_dictation_for_late_request() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        let paste = server.paste("late dictation");
        paste.claim(NONE).unwrap();
        assert!(paste.transfer_to(dest_window).is_err());
        // No restore and no key retry: the retained selection serves the same
        // dictation to a request arriving after the timeout.
        paste.retain();
        let utf8 = atom(&destination, b"UTF8_STRING");
        assert_eq!(
            request(&destination, dest_window, utf8, false).data,
            b"late dictation"
        );
    }

    #[test]
    fn target_types_legacy_property_and_raw_snapshot_are_preserved() {
        let server = Server::start();
        let (client, window) = server.client();
        let mut paste = server.paste("caf\u{e9}");
        let utf8 = atom(&client, b"UTF8_STRING");
        let text = atom(&client, b"TEXT");
        let string = u32::from(AtomEnum::STRING);
        let raw = atom(&client, b"application/x-synthetic");
        paste.contents.insert(
            raw,
            Property {
                type_: raw,
                format: 16,
                data: vec![1, 2, 3, 4],
            },
        );
        let files = atom(&client, b"text/uri-list");
        paste.contents.insert(
            files,
            Property {
                type_: files,
                format: 8,
                data: b"file:///tmp/synthetic-file.txt\r\n".to_vec(),
            },
        );
        paste.claim(NONE).unwrap();
        paste.retain();
        let advertised = request(&client, window, atom(&client, b"TARGETS"), false);
        assert_eq!(
            (advertised.type_, advertised.format),
            (AtomEnum::ATOM.into(), 32)
        );
        let targets: Vec<_> = advertised
            .data
            .chunks_exact(4)
            .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
            .collect();
        assert!(targets.contains(&string) && targets.contains(&text) && targets.contains(&utf8));
        let latin = request(&client, window, string, true);
        assert_eq!(
            (latin.type_, latin.format, latin.data),
            (string, 8, b"caf\xe9".to_vec())
        );
        let value = request(&client, window, text, false);
        assert_eq!(
            (value.type_, value.format, value.data),
            (utf8, 8, "caf\u{e9}".as_bytes().to_vec())
        );
        let next = server.paste("replacement");
        let (owner, saved) = next.snapshot().unwrap();
        assert_eq!(
            (
                saved[&raw].type_,
                saved[&raw].format,
                saved[&raw].data.clone()
            ),
            (raw, 16, vec![1, 2, 3, 4])
        );
        next.claim(owner).unwrap();
        let mut next = next;
        next.restore(saved).unwrap();
        next.retain();
        assert_eq!(request(&client, window, raw, false).data, vec![1, 2, 3, 4]);
        assert_eq!(
            request(&client, window, files, false).data,
            b"file:///tmp/synthetic-file.txt\r\n"
        );
    }

    #[test]
    fn incr_and_oversized_payloads_fail_before_claiming_or_sending_keys() {
        let server = Server::start();
        let (client, _) = server.client();
        let mut original = server.paste("original");
        let raw = atom(&client, b"application/x-large-synthetic");
        original.contents.insert(
            raw,
            Property {
                type_: original.incr,
                format: 32,
                data: 1_000_000u32.to_ne_bytes().to_vec(),
            },
        );
        original.claim(NONE).unwrap();
        let original_owner = original.window;
        original.retain();
        let replacement = server.paste("replacement");
        assert!(
            replacement.snapshot().is_err(),
            "INCR cannot be snapshotted as ordinary bytes"
        );
        assert_eq!(
            replacement.owner().unwrap(),
            original_owner,
            "old clipboard remains owned"
        );
        let oversized = "x".repeat(client.maximum_request_bytes());
        assert!(PasteSelection::connect(&oversized, Some(&server.display)).is_err());
        assert_eq!(replacement.owner().unwrap(), original_owner);
    }

    #[test]
    fn latin1_string_is_not_advertised_for_unrepresentable_unicode() {
        let server = Server::start();
        let (client, window) = server.client();
        let paste = server.paste("synthetic \u{03bb}");
        paste.claim(NONE).unwrap();
        paste.retain();
        let advertised = request(&client, window, atom(&client, b"TARGETS"), false);
        let targets: Vec<_> = advertised
            .data
            .chunks_exact(4)
            .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
            .collect();
        assert!(!targets.contains(&u32::from(AtomEnum::STRING)));
        assert_eq!(
            request(&client, window, atom(&client, b"TEXT"), false).data,
            "synthetic \u{03bb}".as_bytes()
        );
    }

    fn select_key_events(conn: &RustConnection, window: u32) {
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS),
        )
        .unwrap()
        .check()
        .unwrap();
    }

    /// Wait for the first KeyPress; returns whether `known` was already set.
    fn key_arrived_after(conn: &RustConnection, known: &std::sync::atomic::AtomicBool) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(Event::KeyPress(_)) = conn.poll_for_event().unwrap() {
                return known.load(SeqCst);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("no Ctrl+V reached the destination");
    }

    /// #3133: a GTK4 client (Ghostty) asks the new owner for TARGETS shortly
    /// after the claim and forwards a raw ^V to the pty when the key beats the
    /// answer. The destination here queries after a toolkit-sized delay.
    #[test]
    fn paste_key_waits_for_the_destinations_format_query() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let server = Server::start();
        let (destination, dest_window) = server.client();
        select_key_events(&destination, dest_window);
        focus(&destination, dest_window);
        let paste = server.paste("synthetic dictation");
        paste.claim(NONE).unwrap();
        let known = Arc::new(AtomicBool::new(false));
        let gtk = {
            let (destination, known) = (destination.clone(), known.clone());
            let window = paste.window();
            std::thread::spawn(move || {
                // XFixes owner-change notice plus main-loop latency.
                while destination
                    .get_selection_owner(atom(&destination, b"CLIPBOARD"))
                    .unwrap()
                    .reply()
                    .unwrap()
                    .owner
                    != window
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::thread::sleep(Duration::from_millis(30));
                let (targets, property) = (
                    atom(&destination, b"TARGETS"),
                    atom(&destination, b"TEST_RESULT"),
                );
                destination
                    .convert_selection(
                        dest_window,
                        atom(&destination, b"CLIPBOARD"),
                        targets,
                        property,
                        CURRENT_TIME,
                    )
                    .unwrap()
                    .check()
                    .unwrap();
                // One event loop, like a toolkit: report what was known when
                // the first key event was dispatched.
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    match destination.poll_for_event().unwrap() {
                        Some(Event::SelectionNotify(event)) if event.property != NONE => {
                            known.store(true, SeqCst);
                        }
                        Some(Event::KeyPress(_)) => return known.load(SeqCst),
                        _ => std::thread::sleep(Duration::from_millis(1)),
                    }
                }
                panic!("no Ctrl+V reached the destination");
            })
        };
        assert!(paste.send_paste(dest_window).unwrap());
        assert!(
            gtk.join().unwrap(),
            "Ctrl+V reached the destination before its TARGETS answer"
        );
        assert!(known.load(SeqCst));
    }

    /// A window that hangs from before the claim: it must not get the key until
    /// it has asked and has the answer, however long it takes; one that never
    /// answers gets none.
    #[test]
    fn busy_window_gets_the_key_only_after_it_caught_up() {
        let server = Server::start();
        for busy in [Duration::from_millis(600), Duration::from_secs(6)] {
            let (window_conn, window) = server.client();
            select_key_events(&window_conn, window);
            let protocols = atom(&window_conn, b"WM_PROTOCOLS");
            let ping = atom(&window_conn, b"_NET_WM_PING");
            window_conn
                .change_property32(
                    PropMode::REPLACE,
                    window,
                    protocols,
                    AtomEnum::ATOM,
                    &[ping],
                )
                .unwrap()
                .check()
                .unwrap();
            focus(&window_conn, window);
            let paste = server.paste("synthetic dictation");
            paste.claim(paste.owner().unwrap()).unwrap();
            let sender = std::thread::spawn(move || paste.send_paste(window).map_err(|_| ()));
            std::thread::sleep(busy);
            // What GTK does on the owner change that waited in its queue.
            window_conn
                .convert_selection(
                    window,
                    atom(&window_conn, b"CLIPBOARD"),
                    atom(&window_conn, b"TARGETS"),
                    atom(&window_conn, b"TEST_RESULT"),
                    CURRENT_TIME,
                )
                .unwrap();
            let root = window_conn.setup().roots[0].root;
            let mut known = false;
            let mut keyed = None;
            while !sender.is_finished() || window_conn.poll_for_event().unwrap().is_some() {
                match window_conn.poll_for_event().unwrap() {
                    Some(Event::ClientMessage(mut event)) => {
                        event.window = root;
                        let to = EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT;
                        window_conn
                            .send_event(false, root, to, event)
                            .unwrap()
                            .check()
                            .unwrap();
                    }
                    Some(Event::SelectionNotify(event)) => known = event.property != NONE,
                    Some(Event::KeyPress(_)) => keyed = keyed.or(Some(known)),
                    _ => std::thread::sleep(Duration::from_millis(1)),
                }
            }
            if busy < PasteSelection::PING_PATIENCE {
                assert_eq!(sender.join().unwrap(), Ok(true));
                assert_eq!(keyed, Some(true), "key before the formats were known");
            } else {
                assert_eq!(sender.join().unwrap(), Err(()));
                assert_eq!(keyed, None, "a key for a window that did not answer");
            }
        }
    }

    /// Chrome reads the text once before the read that it pastes.
    #[test]
    fn destination_that_reads_twice_gets_the_dictation_twice() {
        let server = Server::start();
        let (destination, window) = server.client();
        focus(&destination, window);
        let paste = server.paste("synthetic dictation");
        paste.claim(NONE).unwrap();
        let sender = std::thread::spawn(move || {
            paste.transfer_to(window).unwrap();
            paste.serve_late_reads(window).unwrap();
        });
        let utf8 = atom(&destination, b"UTF8_STRING");
        for _ in 0..2 {
            let read = request(&destination, window, utf8, false);
            assert_eq!(read.data, b"synthetic dictation");
            std::thread::sleep(Duration::from_millis(100));
        }
        // A new copy ends the wait at once.
        let started = Instant::now();
        let clipboard = atom(&destination, b"CLIPBOARD");
        destination
            .set_selection_owner(window, clipboard, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        sender.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn format_wait_refuses_other_clients() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        let (manager, manager_window) = server.client();
        select_key_events(&destination, dest_window);
        focus(&destination, dest_window);
        let paste = server.paste("synthetic dictation");
        paste.claim(NONE).unwrap();
        // The destination stays silent, so the wait runs its full grace and
        // the manager's request lands inside it.
        let sender = std::thread::spawn(move || paste.send_paste(dest_window).unwrap());
        refused_request(&manager, manager_window, atom(&manager, b"TARGETS"));
        assert!(sender.join().unwrap());
    }

    #[test]
    fn silent_destination_gets_the_key_after_a_bounded_wait() {
        let server = Server::start();
        let (destination, dest_window) = server.client();
        select_key_events(&destination, dest_window);
        focus(&destination, dest_window);
        let paste = server.paste("synthetic dictation");
        paste.claim(NONE).unwrap();
        let started = Instant::now();
        assert!(paste.send_paste(dest_window).unwrap());
        let waited = started.elapsed();
        assert!(waited >= PasteSelection::FORMATS_GRACE, "{waited:?}");
        assert!(waited < Duration::from_secs(1), "{waited:?}");
        assert!(key_arrived_after(
            &destination,
            &std::sync::atomic::AtomicBool::new(true)
        ));
    }

    #[test]
    fn changed_focus_sends_no_paste_keys() {
        let server = Server::start();
        let (client, first) = server.client();
        let (other, second) = server.client();
        focus(&client, first);
        let paste = server.paste("focus dictation");
        paste.claim(NONE).unwrap();
        focus(&other, second);
        assert!(!paste.send_paste(first).unwrap());
        paste.retain();
        assert_eq!(
            request(&other, second, atom(&other, b"UTF8_STRING"), false).data,
            b"focus dictation"
        );
    }
}
