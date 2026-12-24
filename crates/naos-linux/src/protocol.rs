//! What is said on the control socket, and which requests are allowed when.
//!
//! The protocol is one JSON object per line in each direction. A client
//! sends `{"request": "pause"}` and gets back `{"ok": null}`,
//! `{"ok": {...}}` for a request that has something to say, or
//! `{"error": "..."}`.
//!
//! Nothing in this file does any I/O or touches a VM. [`Lines`] cuts a
//! stream of bytes into lines, and [`State::after`] says what a request
//! does to a VM in a given state, so both can be tested as plain functions.

use serde::{Deserialize, Serialize};

use crate::config::VmConfig;

/// The longest line a client may send. A request is a few dozen bytes; a
/// VM's definition, which later requests will carry, is a few hundred.
pub const MAX_LINE: usize = 64 * 1024;

/// What a client may ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Request {
    /// The VM's state and its definition.
    Info,
    /// Stop the guest where it is.
    Pause,
    /// Let a paused guest go on.
    Resume,
    /// End the VM, as pulling its plug would. This is not a request to
    /// the guest.
    Stop,
    /// End the process, stopping the VM first.
    Shutdown,
}

/// One line from a client.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestLine {
    /// What is asked for.
    pub request: Request,
}

/// One line to a client.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Response {
    /// The request was done. `info` has something to say; the others do
    /// not.
    Ok(Option<Info>),
    /// The request was refused or failed, and why. Nothing changed.
    Error(String),
}

/// The answer to `info`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    /// What the VM is doing.
    pub state: State,
    /// The VM's definition.
    pub config: VmConfig,
}

/// What a VM is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// The guest is running.
    Running,
    /// The guest is stopped where it was, and can go on.
    Paused,
    /// The VM has ended.
    Stopped,
}

impl State {
    /// The state a VM in this state is in after `request`, or why the
    /// request is refused. A refused request changes nothing.
    pub fn after(self, request: Request) -> Result<Self, &'static str> {
        match (request, self) {
            (Request::Info, state) => Ok(state),
            (Request::Shutdown, _) | (Request::Stop, Self::Running | Self::Paused) => {
                Ok(Self::Stopped)
            }

            (Request::Pause, Self::Running) => Ok(Self::Paused),
            (Request::Pause, Self::Paused) => Err("the VM is already paused"),
            (Request::Resume, Self::Paused) => Ok(Self::Running),
            (Request::Resume, Self::Running) => Err("the VM is not paused"),

            (Request::Pause | Request::Resume | Request::Stop, Self::Stopped) => {
                Err("the VM has stopped")
            }
        }
    }
}

/// Read one line as a request. The error is for the client.
pub fn parse(line: &[u8]) -> Result<Request, String> {
    // Through a map first: read straight into the struct, a JSON array of
    // the fields' values would be taken for one too.
    serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(line)
        .and_then(|object| serde_json::from_value::<RequestLine>(object.into()))
        .map(|line| line.request)
        .map_err(|error| format!("not a request: {error}"))
}

/// A response as the line to send, with its newline.
pub fn line(response: &Response) -> Vec<u8> {
    // Serializing these types cannot fail: every map key is a string.
    let mut line = serde_json::to_vec(response).unwrap_or_else(|_| b"{\"error\":\"\"}".to_vec());
    line.push(b'\n');
    line
}

/// A request as the line to send, with its newline.
pub fn request_line(request: Request) -> Vec<u8> {
    let mut line = serde_json::to_vec(&RequestLine { request }).unwrap_or_default();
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
        Info, Lines, MAX_LINE, Request, RequestLine, Response, State, TooLong, line, parse,
        request_line,
    };
    use crate::config::VmConfig;

    // Every request in every state: allowed or refused, and the state
    // afterwards.
    #[test]
    fn every_request_in_every_state() {
        use Request::{Info, Pause, Resume, Shutdown, Stop};
        use State::{Paused, Running, Stopped};

        let table = [
            (Running, Info, Ok(Running)),
            (Running, Pause, Ok(Paused)),
            (Running, Resume, Err("the VM is not paused")),
            (Running, Stop, Ok(Stopped)),
            (Running, Shutdown, Ok(Stopped)),
            (Paused, Info, Ok(Paused)),
            (Paused, Pause, Err("the VM is already paused")),
            (Paused, Resume, Ok(Running)),
            (Paused, Stop, Ok(Stopped)),
            (Paused, Shutdown, Ok(Stopped)),
            (Stopped, Info, Ok(Stopped)),
            (Stopped, Pause, Err("the VM has stopped")),
            (Stopped, Resume, Err("the VM has stopped")),
            (Stopped, Stop, Err("the VM has stopped")),
            (Stopped, Shutdown, Ok(Stopped)),
        ];
        for (state, request, after) in table {
            assert_eq!(state.after(request), after, "{request:?} when {state:?}");
        }
        // Nothing was left out of the table.
        let states = [Running, Paused, Stopped];
        assert_eq!(table.len(), states.len() * Request::value_variants().len());
        for state in states {
            for request in Request::value_variants() {
                let listed = table
                    .iter()
                    .filter(|row| (row.0, row.1) == (state, *request));
                assert_eq!(listed.count(), 1, "{request:?} when {state:?}");
            }
        }
    }

    #[test]
    fn a_request_is_one_json_object_with_one_field() {
        for (text, request) in [
            ("info", Request::Info),
            ("pause", Request::Pause),
            ("resume", Request::Resume),
            ("stop", Request::Stop),
            ("shutdown", Request::Shutdown),
        ] {
            let json = format!(r#"{{"request": "{text}"}}"#);
            assert_eq!(parse(json.as_bytes()), Ok(request));
            // What the client sends is what the server reads, and the
            // name on the command line is the name on the wire.
            let sent = request_line(request);
            assert_eq!(sent.last(), Some(&b'\n'));
            assert_eq!(parse(&sent[..sent.len() - 1]), Ok(request));
            assert_eq!(request.to_possible_value().unwrap().get_name(), text);
        }
        assert_eq!(Request::value_variants().len(), 5);
    }

    #[test]
    fn what_is_not_a_request_is_refused_with_a_reason() {
        for bad in [
            "",
            "info",
            "{}",
            r#"{"request": "reboot"}"#,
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
            config: VmConfig::new(PathBuf::from("/k")),
        }));
        let sent = line(&info);
        let text = std::str::from_utf8(&sent).unwrap();
        assert!(
            text.starts_with(r#"{"ok":{"state":"paused","config":{"kernel":"/k","#),
            "{text}"
        );
        assert_eq!(serde_json::from_slice::<Response>(&sent).unwrap(), info);
        // The request line reads back too.
        let request: RequestLine = serde_json::from_slice(&request_line(Request::Stop)).unwrap();
        assert_eq!(request.request, Request::Stop);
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
            Ok(Request::Pause)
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
}
