//! The server for one client, over standard input and output: a message is a line

use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use super::{beside, is_message, Server, Session, Taken};
use crate::parallel::locked;

/// The lines that go to the client
struct Output {
    server: Arc<Server>,
    lines: Mutex<io::Stdout>,
}

impl Output {
    /// Say something. Once nobody hears it any more, the program has nothing left to do.
    fn say(&self, line: &str) {
        let mut lines = locked(&self.lines);
        let said = lines.write_all(format!("{line}\n").as_bytes());
        if said.and_then(|()| lines.flush()).is_err() {
            let server = Arc::clone(&self.server);
            let _ = beside(move || server.leave());
        }
    }
}

/// Serve until the client closes its end
pub(super) fn serve(server: &Arc<Server>) -> ! {
    let session = Arc::new(Session::new());
    let output = Arc::new(Output {
        server: Arc::clone(server),
        lines: Mutex::new(io::stdout()),
    });
    for line in io::stdin().lock().split(b'\n') {
        let Ok(line) = line else {
            break;
        };
        // Something else has no sender that waits for an answer
        let message = serde_json::from_slice(&line).ok();
        let Some(message): Option<Value> = message.filter(is_message) else {
            continue;
        };
        match server.take(&session, &message) {
            Taken::Noted => {}
            Taken::Answer(answer) => output.say(&answer),
            Taken::Call(call) => {
                let output = Arc::clone(&output);
                call.start(move |answer| output.say(&answer));
            }
        }
    }
    server.leave()
}
