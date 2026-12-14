//! The Telnet protocol (RFC 854), enough for logging in to routers,
//! switches and old servers: it separates the server's text from its
//! option negotiation, and answers the negotiation.
//!
//! Oxterm offers the terminal type (RFC 1091, "XTERM-256COLOR") and window
//! size (RFC 1073), and asks the server to echo and to suppress go-ahead
//! (RFC 857, 858). Everything else is politely refused.

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

const ECHO: u8 = 1;
const SUPPRESS_GO_AHEAD: u8 = 3;
const TERMINAL_TYPE: u8 = 24;
const WINDOW_SIZE: u8 = 31;

const TERMINAL_TYPE_IS: u8 = 0;
const TERMINAL_TYPE_SEND: u8 = 1;

/// The terminal type Oxterm reports.
const TERMINAL_NAME: &[u8] = b"XTERM-256COLOR";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Data,
    /// After IAC.
    Command,
    /// After IAC WILL/WONT/DO/DONT: waiting for the option.
    Option(u8),
    /// Inside IAC SB ... IAC SE.
    Sub,
    /// IAC inside a sub-negotiation.
    SubIac,
}

/// One Telnet connection's protocol state.
pub struct Telnet {
    state: State,
    sub: Vec<u8>,
    /// The server agreed to hear our window size, so send it on resize.
    window_size_on: bool,
    size: (u16, u16),
    /// The previous byte sent was a CR, for the CR-LF rule.
    last_was_cr: bool,
    /// (verb, option) pairs already sent, so an answer to our own request
    /// isn't answered again, which could loop forever (RFC 854).
    said: Vec<(u8, u8)>,
}

impl Default for Telnet {
    fn default() -> Self {
        Self::new()
    }
}

impl Telnet {
    pub fn new() -> Self {
        Self {
            state: State::Data,
            sub: Vec::new(),
            window_size_on: false,
            size: (80, 24),
            last_was_cr: false,
            said: Vec::new(),
        }
    }

    /// Add `IAC verb option` to `out`, unless it was already said.
    fn say(&mut self, verb: u8, option: u8, out: &mut Vec<u8>) {
        if !self.said.contains(&(verb, option)) {
            self.said.push((verb, option));
            out.extend([IAC, verb, option]);
        }
    }

    /// What to send right after connecting: the options Oxterm wants.
    pub fn greeting(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        self.say(DO, SUPPRESS_GO_AHEAD, &mut out);
        self.say(WILL, TERMINAL_TYPE, &mut out);
        self.say(WILL, WINDOW_SIZE, &mut out);
        out
    }

    /// Split bytes from the server into text for the terminal and replies
    /// to send back.
    pub fn receive(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut text = Vec::with_capacity(input.len());
        let mut replies = Vec::new();
        for &b in input {
            self.state = match self.state {
                State::Data if b == IAC => State::Command,
                State::Data => {
                    // NUL after CR is padding; drop it.
                    if !(b == 0 && text.last() == Some(&b'\r')) {
                        text.push(b);
                    }
                    State::Data
                }
                State::Command => match b {
                    IAC => {
                        text.push(IAC); // an escaped 255
                        State::Data
                    }
                    WILL | WONT | DO | DONT => State::Option(b),
                    SB => {
                        self.sub.clear();
                        State::Sub
                    }
                    _ => State::Data, // NOP, GA, ... nothing to do
                },
                State::Option(verb) => {
                    self.negotiate(verb, b, &mut replies);
                    State::Data
                }
                State::Sub if b == IAC => State::SubIac,
                State::Sub => {
                    if self.sub.len() < 256 {
                        self.sub.push(b);
                    }
                    State::Sub
                }
                State::SubIac => match b {
                    SE => {
                        self.subnegotiation(&mut replies);
                        State::Data
                    }
                    _ => {
                        self.sub.push(b);
                        State::Sub
                    }
                },
            };
        }
        (text, replies)
    }

    fn negotiate(&mut self, verb: u8, option: u8, replies: &mut Vec<u8>) {
        match (verb, option) {
            // The server will echo / suppress go-ahead: what we want.
            (WILL, ECHO | SUPPRESS_GO_AHEAD) => self.say(DO, option, replies),
            (WILL, _) => self.say(DONT, option, replies),
            (DO, TERMINAL_TYPE) => self.say(WILL, TERMINAL_TYPE, replies),
            (DO, WINDOW_SIZE) => {
                self.say(WILL, WINDOW_SIZE, replies);
                self.window_size_on = true;
                replies.extend(self.window_size_message());
            }
            (DO, _) => self.say(WONT, option, replies),
            (DONT, WINDOW_SIZE) => self.window_size_on = false,
            // WONT and DONT need no answer unless they change something.
            _ => {}
        }
    }

    fn subnegotiation(&mut self, replies: &mut Vec<u8>) {
        if self.sub.as_slice() == [TERMINAL_TYPE, TERMINAL_TYPE_SEND] {
            replies.extend([IAC, SB, TERMINAL_TYPE, TERMINAL_TYPE_IS]);
            replies.extend_from_slice(TERMINAL_NAME);
            replies.extend([IAC, SE]);
        }
    }

    fn window_size_message(&self) -> Vec<u8> {
        let (cols, rows) = self.size;
        let mut msg = vec![IAC, SB, WINDOW_SIZE];
        for byte in cols.to_be_bytes().into_iter().chain(rows.to_be_bytes()) {
            msg.push(byte);
            if byte == IAC {
                msg.push(IAC);
            }
        }
        msg.extend([IAC, SE]);
        msg
    }

    /// The terminal was resized: what to tell the server, if anything.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Vec<u8> {
        self.size = (cols, rows);
        if self.window_size_on {
            self.window_size_message()
        } else {
            Vec::new()
        }
    }

    /// Encode keystrokes for the wire: 255 is doubled, and a lone CR (the
    /// Enter key) becomes CR LF, Telnet's end of line.
    pub fn send(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len() + 2);
        for &b in input {
            match b {
                IAC => out.extend([IAC, IAC]),
                b'\r' => out.extend([b'\r', b'\n']),
                // CR LF typed or pasted: the CR already brought the LF.
                b'\n' if self.last_was_cr => {}
                b => out.push(b),
            }
            self.last_was_cr = b == b'\r';
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_passes_and_commands_are_removed() {
        let mut t = Telnet::new();
        let (text, replies) = t.receive(b"Hello\r\0\xff\xffx\xff\xf1!");
        assert_eq!(text, b"Hello\r\xffx!");
        assert!(replies.is_empty());
    }

    #[test]
    fn negotiation_is_answered() {
        let mut t = Telnet::new();
        t.resize(120, 40);
        // Server: WILL ECHO, DO TTYPE, DO NAWS, DO LINEMODE(34), WILL STATUS(5).
        let (text, replies) = t.receive(&[
            IAC,
            WILL,
            ECHO,
            IAC,
            DO,
            TERMINAL_TYPE,
            IAC,
            DO,
            WINDOW_SIZE,
            IAC,
            DO,
            34,
            IAC,
            WILL,
            5,
        ]);
        assert!(text.is_empty());
        let mut expected = vec![
            IAC,
            DO,
            ECHO,
            IAC,
            WILL,
            TERMINAL_TYPE,
            IAC,
            WILL,
            WINDOW_SIZE,
        ];
        expected.extend([IAC, SB, WINDOW_SIZE, 0, 120, 0, 40, IAC, SE]);
        expected.extend([IAC, WONT, 34, IAC, DONT, 5]);
        assert_eq!(replies, expected);

        // Window size is sent again on resize, with 255 escaped.
        assert_eq!(
            t.resize(255, 50),
            [IAC, SB, WINDOW_SIZE, 0, IAC, IAC, 0, 50, IAC, SE]
        );
    }

    #[test]
    fn terminal_type_is_reported() {
        let mut t = Telnet::new();
        // Split across reads to check the state carries over.
        let (_, first) = t.receive(&[IAC, SB, TERMINAL_TYPE]);
        assert!(first.is_empty());
        let (_, replies) = t.receive(&[TERMINAL_TYPE_SEND, IAC, SE]);
        let mut expected = vec![IAC, SB, TERMINAL_TYPE, TERMINAL_TYPE_IS];
        expected.extend_from_slice(b"XTERM-256COLOR");
        expected.extend([IAC, SE]);
        assert_eq!(replies, expected);
    }

    #[test]
    fn answers_to_our_requests_are_not_repeated() {
        let mut t = Telnet::new();
        let greeting = t.greeting();
        assert_eq!(
            greeting,
            [
                IAC,
                DO,
                SUPPRESS_GO_AHEAD,
                IAC,
                WILL,
                TERMINAL_TYPE,
                IAC,
                WILL,
                WINDOW_SIZE
            ]
        );
        // The server agrees: no WILL/DO back, only the window size.
        let (_, replies) = t.receive(&[
            IAC,
            WILL,
            SUPPRESS_GO_AHEAD,
            IAC,
            DO,
            TERMINAL_TYPE,
            IAC,
            DO,
            WINDOW_SIZE,
        ]);
        assert_eq!(replies, [IAC, SB, WINDOW_SIZE, 0, 80, 0, 24, IAC, SE]);
    }

    #[test]
    fn keystrokes_are_encoded() {
        let mut t = Telnet::new();
        assert_eq!(t.send(b"ls\r"), b"ls\r\n");
        assert_eq!(t.send(b"a\r\nb\xff"), b"a\r\nb\xff\xff");
        // Window size isn't sent before the server asks for it.
        assert!(t.resize(100, 30).is_empty());
    }
}
