//! What is said on the control socket, and which requests are allowed when.
//!
//! The protocol is one JSON object per line in each direction. A client
//! sends `{"request": "pause"}` and gets back `{"ok": null}`,
//! `{"ok": {...}}` for a request that has something to say, or
//! `{"error": "..."}`. One request carries more than its name: `create`
//! has the VM's definition, as `{"request": "create", "config": {...}}`.
//!
//! One request is answered more than once: `watch`. Its first answer is
//! what `info` says, and after it comes one more line, of the same shape,
//! each time what `info` says changes, for as long as the connection is
//! open. A connection that has sent `watch` may send nothing more.
//!
//! Nothing in this file does any I/O or touches a VM. [`Lines`] cuts a
//! stream of bytes into lines, and [`State::after`] says what a request
//! does to a VM in a given state, so both can be tested as plain functions.

use serde::{Deserialize, Serialize};

use crate::config::VmConfig;

/// The longest line a client may send. A request is a few dozen bytes; a
/// VM's definition, which `create` carries, is a few hundred.
pub const MAX_LINE: usize = 64 * 1024;

/// Which protocol this is: the number `info` gives as `protocol`. It goes
/// up when a client written for the one before would be wrong about what a
/// VMM says or does. A request or a field that is only new does not count.
pub const VERSION: u32 = 1;

/// What a client may ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "clap"), derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Request {
    /// The VM's state and its definition.
    Info,
    /// What `info` says now, and again at every change, on a connection
    /// that is held open.
    Watch,
    /// Stop the guest where it is.
    Pause,
    /// Let a paused guest go on.
    Resume,
    /// End the VM, as pulling its plug would. This is not a request to
    /// the guest.
    Stop,
    /// Give naos a VM's definition. It needs a definition file.
    Create,
    /// Start the VM that was created.
    Start,
    /// Stop the guest and start it again from its definition.
    Reboot,
    /// Forget a VM that is stopped, or was created and never started, so
    /// that another can be created.
    Delete,
    /// End the process, stopping the VM first.
    Shutdown,
}

/// What a VMM does with the VMs it is given. It belongs to the process and
/// not to a definition: it is about whether a definition may be replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    /// One VM, and the process ends when it does.
    OneShot,
    /// The process outlives its VMs: a guest that resets is booted again,
    /// one that halts leaves a stopped VM, and a VM can be deleted and
    /// another created.
    Reusable,
}

/// One line from a client.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestLine {
    /// What is asked for.
    pub request: Request,
    /// The VM's definition, with `create` and with nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<VmConfig>,
}

/// One line to a client.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::large_enum_variant,
    reason = "a response is made, written and dropped: none is kept, so a box would only add an allocation"
)]
pub enum Response {
    /// The request was done. `info` has something to say; the others do
    /// not.
    Ok(Option<Info>),
    /// The request was refused or failed, and why. Nothing changed, with
    /// one exception that says so: a `reboot` that stopped the VM and
    /// could not boot it again.
    Error(String),
}

/// How the last thing asked of a VM went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Nothing is wrong.
    None,
    /// It failed, and the VM is in the state that left it in: created,
    /// say, for a VM that could not be started.
    Error,
}

/// The answer to `info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    /// What the VM is doing.
    pub state: State,
    /// Whether the last thing asked of the VM failed.
    pub status: Status,
    /// Why it failed, when it did.
    pub error: Option<String>,
    /// What this VMM does with the VMs it is given.
    pub rule: Rule,
    /// The VM's definition, if there is a VM.
    pub config: Option<VmConfig>,
    /// The name this VMM was given with `--id`, if it was given one. A
    /// VMM repeats it and makes nothing of it: it is how whoever started
    /// the process can tell that this is the one it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The VMM's process.
    pub pid: u32,
    /// The protocol the VMM speaks: [`VERSION`].
    pub protocol: u32,
}

/// What a VM is doing.
///
/// The states whose names end in `-ing` are a request under way, and each
/// leads to the state named after it. The control thread does one thing at
/// a time, so only `info`, which the API thread answers, can see one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// There is no VM, and there has not been one.
    Empty,
    /// A definition is being taken.
    Creating,
    /// There is a VM's definition, and it has not been started.
    Created,
    /// The VM is being built and its guest started.
    Starting,
    /// The guest is running.
    Running,
    /// The guest is stopped where it was, and can go on.
    Paused,
    /// The VM's threads are being stopped.
    Stopping,
    /// The VM has ended. Its definition is still there.
    Stopped,
    /// The VM is being forgotten.
    Deleting,
    /// There is no VM: the last one was deleted.
    Deleted,
}

impl State {
    /// The state a VM in this state is in after `request`, under `rule`,
    /// or why the request is refused. A refused request changes nothing.
    ///
    /// For `shutdown`, and for `stop` under the one-shot rule, the process
    /// ends, and the state returned is the one a running VM ends in.
    ///
    /// One thing is not decided here: whether a one-shot VMM has already
    /// had its VM. That is a count and not a state, and the one function
    /// that creates a VM checks it (`Control::create`).
    ///
    /// # Errors
    ///
    /// The request is not allowed in this state under this rule. The
    /// error is the reason, as a client is told it.
    pub fn after(self, request: Request, rule: Rule) -> Result<Self, &'static str> {
        const NO_VM: &str = "there is no VM";
        const NOT_STARTED: &str = "the VM has not been started";
        const BUSY: &str = "the VM is changing state";
        const STOPPED: &str = "the VM has stopped";
        const ONE_SHOT: &str = "this is a one-shot VMM: start naos with --reusable for this";

        match (request, self) {
            (Request::Info | Request::Watch, state) => Ok(state),
            (Request::Shutdown, _) | (Request::Stop, Self::Running | Self::Paused) => {
                Ok(Self::Stopped)
            }
            // Not met by a request that waits its turn: the control thread
            // is in one of these only while it is doing something else.
            (_, Self::Creating | Self::Starting | Self::Stopping | Self::Deleting) => Err(BUSY),

            (Request::Reboot | Request::Delete, _) if rule == Rule::OneShot => Err(ONE_SHOT),

            (Request::Create, Self::Empty | Self::Deleted) => Ok(Self::Created),
            (Request::Create, Self::Stopped) => {
                Err("there is a stopped VM: delete it before creating another")
            }
            (Request::Create, _) => Err("there is already a VM"),
            (_, Self::Empty | Self::Deleted) => Err(NO_VM),

            (Request::Start, Self::Created)
            | (Request::Resume, Self::Paused)
            | (Request::Reboot, Self::Running | Self::Paused) => Ok(Self::Running),
            (Request::Start | Request::Reboot, Self::Stopped) => {
                Err("the VM has stopped: delete it and create it again")
            }
            (Request::Start, Self::Running | Self::Paused) => Err("the VM is already running"),

            (Request::Pause, Self::Running) => Ok(Self::Paused),
            (Request::Pause, Self::Paused) => Err("the VM is already paused"),
            (Request::Resume, Self::Running) => Err("the VM is not paused"),

            (Request::Delete, Self::Created | Self::Stopped) => Ok(Self::Deleted),
            (Request::Delete, Self::Running | Self::Paused) => {
                Err("stop the VM before deleting it")
            }

            (Request::Pause | Request::Resume | Request::Stop | Request::Reboot, Self::Created) => {
                Err(NOT_STARTED)
            }
            (Request::Pause | Request::Resume | Request::Stop, Self::Stopped) => Err(STOPPED),
        }
    }
}

/// Check a name given with `--id`: some text, on one line.
///
/// # Errors
///
/// The name is empty, or has a control character in it. The error says
/// which.
pub fn check_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("an id cannot be empty");
    }
    if id.chars().any(char::is_control) {
        return Err("an id cannot have a control character in it");
    }
    Ok(())
}

/// Read one line as a request. The error is for the client.
///
/// A `create` comes back with a definition that has passed its own
/// checks, and any other request with none.
///
/// # Errors
///
/// The line is not a request: not JSON, a request naos does not know, or
/// a definition that is missing or not valid. The error is what the
/// client is told.
pub fn parse(line: &[u8]) -> Result<RequestLine, String> {
    // Through a map first: read straight into the struct, a JSON array of
    // the fields' values would be taken for one too.
    let line = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(line)
        .and_then(|object| serde_json::from_value::<RequestLine>(object.into()))
        .map_err(|error| format!("not a request: {error}"))?;
    match (&line.config, line.request) {
        (Some(config), Request::Create) => config
            .validate()
            .map_err(|error| format!("not a definition: {error:#}"))?,
        (None, Request::Create) => {
            return Err("create needs the VM's definition, as `config`".to_owned());
        }
        (Some(_), _) => return Err("only create takes a definition".to_owned()),
        (None, _) => {}
    }
    Ok(line)
}

/// A response as the line to send, with its newline.
#[must_use]
pub fn line(response: &Response) -> Vec<u8> {
    // Serializing these types cannot fail: every map key is a string.
    let mut line = serde_json::to_vec(response).unwrap_or_else(|_| b"{\"error\":\"\"}".to_vec());
    line.push(b'\n');
    line
}

/// A request as the line to send, with its newline.
#[must_use]
pub fn request_line(request: &RequestLine) -> Vec<u8> {
    let mut line = serde_json::to_vec(request).unwrap_or_default();
    line.push(b'\n');
    line
}

/// A line that is longer than [`MAX_LINE`].
#[derive(Debug, PartialEq, Eq)]
pub struct TooLong;

/// Cuts the bytes that arrive on a stream into lines.
///
/// A read may bring part of a line, or several lines at once.
#[derive(Debug, Default)]
pub struct Lines {
    /// What has arrived and is not yet a whole line.
    partial: Vec<u8>,
}

impl Lines {
    /// Take in the bytes of one read.
    pub fn push(&mut self, bytes: &[u8]) {
        self.partial.extend_from_slice(bytes);
    }

    /// The next whole line, without its newline, if one has arrived.
    ///
    /// Fails when there is more than [`MAX_LINE`] with no newline in it,
    /// and again on every later call: what follows cannot be told from the
    /// rest of that line.
    ///
    /// # Errors
    ///
    /// [`TooLong`], when more than [`MAX_LINE`] bytes have come with no
    /// end of line.
    pub fn next_line(&mut self) -> Result<Option<Vec<u8>>, TooLong> {
        let Some(end) = self.partial.iter().position(|byte| *byte == b'\n') else {
            return if self.partial.len() > MAX_LINE {
                Err(TooLong)
            } else {
                Ok(None)
            };
        };
        if end > MAX_LINE {
            return Err(TooLong);
        }
        let mut line: Vec<u8> = self.partial.drain(..=end).collect();
        line.pop();
        Ok(Some(line))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::ValueEnum;

    use super::{
        Info, Lines, MAX_LINE, Request, RequestLine, Response, Rule, State, Status, TooLong,
        VERSION, check_id, line, parse, request_line,
    };
    use crate::config::VmConfig;

    const NO_VM: Result<State, &str> = Err("there is no VM");
    const NOT_STARTED: Result<State, &str> = Err("the VM has not been started");
    const BUSY: Result<State, &str> = Err("the VM is changing state");
    const HAS_STOPPED: Result<State, &str> = Err("the VM has stopped");
    const AGAIN: Result<State, &str> = Err("the VM has stopped: delete it and create it again");
    const ALREADY: Result<State, &str> = Err("there is already a VM");
    const ONE_SHOT: Result<State, &str> =
        Err("this is a one-shot VMM: start naos with --reusable for this");

    // Every request in every state under each rule: allowed or refused,
    // and the state afterwards.
    #[test]
    fn every_request_in_every_state_under_each_rule() {
        use Request::{Create, Delete, Info, Pause, Reboot, Resume, Shutdown, Start, Stop, Watch};
        use State::{Created, Deleted, Empty, Paused, Running, Stopped};

        // What both rules agree on.
        let both = [
            (Empty, Info, Ok(Empty)),
            (Empty, Watch, Ok(Empty)),
            (Empty, Create, Ok(Created)),
            (Empty, Start, NO_VM),
            (Empty, Pause, NO_VM),
            (Empty, Resume, NO_VM),
            (Empty, Stop, NO_VM),
            (Empty, Shutdown, Ok(Stopped)),
            (Created, Info, Ok(Created)),
            (Created, Watch, Ok(Created)),
            (Created, Create, ALREADY),
            (Created, Start, Ok(Running)),
            (Created, Pause, NOT_STARTED),
            (Created, Resume, NOT_STARTED),
            (Created, Stop, NOT_STARTED),
            (Created, Shutdown, Ok(Stopped)),
            (Running, Info, Ok(Running)),
            (Running, Watch, Ok(Running)),
            (Running, Create, ALREADY),
            (Running, Start, Err("the VM is already running")),
            (Running, Pause, Ok(Paused)),
            (Running, Resume, Err("the VM is not paused")),
            (Running, Stop, Ok(Stopped)),
            (Running, Shutdown, Ok(Stopped)),
            (Paused, Info, Ok(Paused)),
            (Paused, Watch, Ok(Paused)),
            (Paused, Create, ALREADY),
            (Paused, Start, Err("the VM is already running")),
            (Paused, Pause, Err("the VM is already paused")),
            (Paused, Resume, Ok(Running)),
            (Paused, Stop, Ok(Stopped)),
            (Paused, Shutdown, Ok(Stopped)),
            (Stopped, Info, Ok(Stopped)),
            (Stopped, Watch, Ok(Stopped)),
            (
                Stopped,
                Create,
                Err("there is a stopped VM: delete it before creating another"),
            ),
            (Stopped, Start, AGAIN),
            (Stopped, Pause, HAS_STOPPED),
            (Stopped, Resume, HAS_STOPPED),
            (Stopped, Stop, HAS_STOPPED),
            (Stopped, Shutdown, Ok(Stopped)),
        ];
        // The two requests that only a reusable VMM takes.
        let reusable = [
            (Empty, Reboot, NO_VM),
            (Empty, Delete, NO_VM),
            (Created, Reboot, NOT_STARTED),
            (Created, Delete, Ok(Deleted)),
            (Running, Reboot, Ok(Running)),
            (Running, Delete, Err("stop the VM before deleting it")),
            (Paused, Reboot, Ok(Running)),
            (Paused, Delete, Err("stop the VM before deleting it")),
            (Stopped, Reboot, AGAIN),
            (Stopped, Delete, Ok(Deleted)),
        ];

        for (state, request, after) in both {
            for rule in [Rule::OneShot, Rule::Reusable] {
                let got = state.after(request, rule);
                assert_eq!(got, after, "{request:?} when {state:?}, {rule:?}");
            }
        }
        for (state, request, after) in reusable {
            let got = state.after(request, Rule::Reusable);
            assert_eq!(got, after, "{request:?} when {state:?}, reusable");
            // One-shot refuses both in every state, and for that reason.
            let got = state.after(request, Rule::OneShot);
            assert_eq!(got, ONE_SHOT, "{request:?} when {state:?}, one-shot");
        }

        // Nothing was left out of the tables.
        let states = [Empty, Created, Running, Paused, Stopped];
        let listed: Vec<(State, Request)> = both
            .iter()
            .chain(&reusable)
            .map(|row| (row.0, row.1))
            .collect();
        assert_eq!(listed.len(), states.len() * Request::value_variants().len());
        for state in states {
            for request in Request::value_variants() {
                let times = listed
                    .iter()
                    .filter(|row| **row == (state, *request))
                    .count();
                assert_eq!(times, 1, "{request:?} when {state:?}");
            }
        }
    }

    // What the tables leave out: with no VM it makes no difference whether
    // there ever was one, and a VM that is changing state takes nothing but
    // `info` and `shutdown`.
    #[test]
    fn deleted_is_empty_and_a_vm_changing_state_is_busy() {
        use Request::{Create, Delete, Info, Pause, Reboot, Resume, Shutdown, Start, Stop, Watch};
        use State::{Creating, Deleted, Deleting, Empty, Starting, Stopped, Stopping};

        for rule in [Rule::OneShot, Rule::Reusable] {
            for request in [Info, Watch, Create, Start, Pause, Resume, Stop, Shutdown] {
                let got = Deleted.after(request, rule);
                let same = Empty.after(request, rule);
                let expected = if matches!(request, Info | Watch) {
                    Ok(Deleted)
                } else {
                    same
                };
                assert_eq!(got, expected, "{request:?} when deleted, {rule:?}");
            }
            for state in [Creating, Starting, Stopping, Deleting] {
                for request in Request::value_variants() {
                    let expected = match request {
                        Info | Watch => Ok(state),
                        Shutdown => Ok(Stopped),
                        _ => BUSY,
                    };
                    let got = state.after(*request, rule);
                    assert_eq!(got, expected, "{request:?} when {state:?}, {rule:?}");
                }
            }
        }
        assert_eq!(Deleted.after(Reboot, Rule::Reusable), NO_VM);
        assert_eq!(Deleted.after(Delete, Rule::Reusable), NO_VM);
        assert_eq!(Deleted.after(Delete, Rule::OneShot), ONE_SHOT);
    }

    /// A line with only a request in it.
    fn only(request: Request) -> RequestLine {
        RequestLine {
            request,
            config: None,
        }
    }

    #[test]
    fn a_request_is_one_json_object() {
        for (text, request) in [
            ("info", Request::Info),
            ("watch", Request::Watch),
            ("pause", Request::Pause),
            ("resume", Request::Resume),
            ("stop", Request::Stop),
            ("start", Request::Start),
            ("reboot", Request::Reboot),
            ("delete", Request::Delete),
            ("shutdown", Request::Shutdown),
        ] {
            let json = format!(r#"{{"request": "{text}"}}"#);
            assert_eq!(parse(json.as_bytes()), Ok(only(request)));
            // What the client sends is what the server reads, and the
            // name on the command line is the name on the wire.
            let sent = request_line(&only(request));
            assert_eq!(sent.last(), Some(&b'\n'));
            assert_eq!(parse(&sent[..sent.len() - 1]), Ok(only(request)));
            assert_eq!(request.to_possible_value().unwrap().get_name(), text);
            // None of them takes a definition.
            let json = format!(r#"{{"request": "{text}", "config": {{"kernel": "/k"}}}}"#);
            assert_eq!(
                parse(json.as_bytes()),
                Err("only create takes a definition".to_owned())
            );
        }
        assert_eq!(
            Request::Create.to_possible_value().unwrap().get_name(),
            "create"
        );
        assert_eq!(Request::value_variants().len(), 10);
    }

    #[test]
    fn create_carries_a_definition_that_is_checked() {
        let json = br#"{"request": "create", "config": {"kernel": "/k", "memory_mib": 64}}"#;
        let line = parse(json).unwrap();
        assert_eq!(line.request, Request::Create);
        let config = line.config.as_ref().unwrap();
        assert_eq!(config.memory_mib, 64);
        // It reads back as it was sent.
        let sent = request_line(&line);
        assert_eq!(parse(&sent[..sent.len() - 1]), Ok(line));

        assert_eq!(
            parse(br#"{"request": "create"}"#),
            Err("create needs the VM's definition, as `config`".to_owned())
        );
        // A definition's own rules hold here as they do in a file.
        let unknown = parse(br#"{"request": "create", "config": {"kernel": "/k", "cpus": 2}}"#);
        assert!(unknown.unwrap_err().starts_with("not a request: "));
        let bad = br#"{"request": "create", "config": {"kernel": "/k",
            "net": {"tap": "t", "address": "10.0.0.2/24", "gateway": "10.9.9.9"}}}"#;
        let error = parse(bad).unwrap_err();
        assert!(
            error.starts_with("not a definition: net.gateway:"),
            "{error}"
        );
    }

    #[test]
    fn what_is_not_a_request_is_refused_with_a_reason() {
        for bad in [
            "",
            "info",
            "{}",
            r#"{"request": "restart"}"#,
            r#"{"request": "info", "now": true}"#,
            r#"{"request": 7}"#,
            r#"{"request": "info"} {"request": "info"}"#,
            r#"["info"]"#,
            "\u{0}",
        ] {
            let error = parse(bad.as_bytes()).unwrap_err();
            assert!(error.starts_with("not a request: "), "{bad:?}: {error}");
        }
        assert!(parse(&[0xff, 0xfe]).is_err());
    }

    #[test]
    fn a_response_is_one_line() {
        assert_eq!(line(&Response::Ok(None)), b"{\"ok\":null}\n");
        assert_eq!(
            line(&Response::Error("the VM is not paused".to_owned())),
            b"{\"error\":\"the VM is not paused\"}\n"
        );
        // A newline in a message does not end the line early.
        let two = line(&Response::Error("one\ntwo".to_owned()));
        assert_eq!(
            two.iter().position(|byte| *byte == b'\n'),
            Some(two.len() - 1)
        );

        let info = Response::Ok(Some(Info {
            state: State::Paused,
            status: Status::None,
            error: None,
            rule: Rule::OneShot,
            config: Some(VmConfig::new(PathBuf::from("/k"))),
            id: None,
            pid: 7,
            protocol: VERSION,
        }));
        let sent = line(&info);
        let text = std::str::from_utf8(&sent).unwrap();
        assert!(
            text.starts_with(
                r#"{"ok":{"state":"paused","status":"none","error":null,"rule":"one-shot","config":{"kernel":"/k","#
            ),
            "{text}"
        );
        assert_eq!(serde_json::from_slice::<Response>(&sent).unwrap(), info);

        // With no VM there is no definition to give.
        let empty = Response::Ok(Some(Info {
            state: State::Empty,
            status: Status::None,
            error: None,
            rule: Rule::Reusable,
            config: None,
            id: None,
            pid: 7,
            protocol: VERSION,
        }));
        let text = String::from_utf8(line(&empty)).unwrap();
        assert_eq!(
            text,
            r#"{"ok":{"state":"empty","status":"none","error":null,"rule":"reusable","config":null,"pid":7,"protocol":1}}"#
                .to_owned()
                + "\n"
        );

        // A VM that could not be started is a created one, and says why.
        let failed = Info {
            state: State::Created,
            status: Status::Error,
            error: Some("no kernel".to_owned()),
            rule: Rule::Reusable,
            config: None,
            id: None,
            pid: 7,
            protocol: VERSION,
        };
        let text = serde_json::to_string(&failed).unwrap();
        assert!(
            text.starts_with(r#"{"state":"created","status":"error","error":"no kernel","#),
            "{text}"
        );
        // Every state's name on the wire.
        let names: Vec<String> = [
            State::Empty,
            State::Creating,
            State::Created,
            State::Starting,
            State::Running,
            State::Paused,
            State::Stopping,
            State::Stopped,
            State::Deleting,
            State::Deleted,
        ]
        .iter()
        .map(|state| serde_json::to_string(state).unwrap())
        .collect();
        assert_eq!(
            names.join(" "),
            r#""empty" "creating" "created" "starting" "running" "paused" "stopping" "stopped" "deleting" "deleted""#
        );
    }

    #[test]
    fn lines_come_out_whole_however_the_bytes_arrive() {
        // Part of a line, then the rest and the start of the next.
        let mut lines = Lines::default();
        lines.push(b"{\"request\":");
        assert_eq!(lines.next_line(), Ok(None));
        lines.push(b" \"info\"}\n{\"requ");
        assert_eq!(
            lines.next_line(),
            Ok(Some(b"{\"request\": \"info\"}".to_vec()))
        );
        assert_eq!(lines.next_line(), Ok(None));
        lines.push(b"est\": \"stop\"}\n");
        assert_eq!(
            lines.next_line(),
            Ok(Some(b"{\"request\": \"stop\"}".to_vec()))
        );
        assert_eq!(lines.next_line(), Ok(None));

        // Several in one read, an empty one among them.
        lines.push(b"a\n\nb\nc");
        assert_eq!(lines.next_line(), Ok(Some(b"a".to_vec())));
        assert_eq!(lines.next_line(), Ok(Some(Vec::new())));
        assert_eq!(lines.next_line(), Ok(Some(b"b".to_vec())));
        assert_eq!(lines.next_line(), Ok(None));

        // One byte at a time.
        let mut lines = Lines::default();
        for byte in b"{\"request\": \"pause\"}" {
            lines.push(&[*byte]);
            assert_eq!(lines.next_line(), Ok(None));
        }
        lines.push(b"\n");
        assert_eq!(
            parse(&lines.next_line().unwrap().unwrap()),
            Ok(only(Request::Pause))
        );
    }

    #[test]
    fn a_line_has_a_longest_length() {
        // Exactly the limit is a line.
        let mut lines = Lines::default();
        lines.push(&vec![b'x'; MAX_LINE]);
        assert_eq!(lines.next_line(), Ok(None));
        lines.push(b"\n");
        assert_eq!(lines.next_line().unwrap().unwrap().len(), MAX_LINE);

        // One more is not, whether or not its newline has arrived, and
        // nothing after it is taken for a line.
        let mut lines = Lines::default();
        lines.push(&vec![b'x'; MAX_LINE + 1]);
        assert_eq!(lines.next_line(), Err(TooLong));
        lines.push(b"\n{\"request\": \"info\"}\n");
        assert_eq!(lines.next_line(), Err(TooLong));

        // Megabytes with no newline at all do not pile up as a line.
        let mut lines = Lines::default();
        for _ in 0..64 {
            lines.push(&vec![b'x'; MAX_LINE]);
            if lines.next_line() == Err(TooLong) {
                return;
            }
        }
        panic!("megabytes were taken in without complaint");
    }

    // What a VMM says of itself comes after what it says of its VM, so
    // that a line reads as it did before there was any of it, and a VMM
    // with no name does not mention one.
    #[test]
    fn info_says_who_is_answering() {
        let mut info = Info {
            state: State::Running,
            status: Status::None,
            error: None,
            rule: Rule::Reusable,
            config: None,
            id: Some("web".to_owned()),
            pid: 4242,
            protocol: VERSION,
        };
        let text = serde_json::to_string(&info).unwrap();
        assert!(
            text.ends_with(r#""config":null,"id":"web","pid":4242,"protocol":1}"#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Info>(&text).unwrap(), info);

        info.id = None;
        let text = serde_json::to_string(&info).unwrap();
        assert!(!text.contains("\"id\""), "{text}");
        assert_eq!(serde_json::from_str::<Info>(&text).unwrap(), info);
        assert_eq!(VERSION, 1);
    }

    #[test]
    fn an_id_is_some_text_on_one_line() {
        for id in ["web", "a", "web-1.prod", "with space", "ünïcode", "0"] {
            assert_eq!(check_id(id), Ok(()), "{id:?}");
        }
        assert_eq!(check_id(""), Err("an id cannot be empty"));
        for id in [
            "a\nb",
            "\n",
            "tab\there",
            "nul\0",
            "esc\u{1b}[0m",
            "del\u{7f}",
        ] {
            assert_eq!(
                check_id(id),
                Err("an id cannot have a control character in it"),
                "{id:?}"
            );
        }
    }
}
