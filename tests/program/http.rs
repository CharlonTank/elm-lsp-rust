//! The server over HTTP, as several clients at once reach it

use serde_json::{json, Value};
use std::io::Read;

use crate::support::{
    assert_has, assert_lacks, calling, cli, end_of, initialize, renaming, tell_to_end, Dir,
    HttpServer, Ran,
};

#[test]
fn a_server_at_a_loopback_address_answers_only_what_is_addressed_to_this_machine() {
    // The second is the same address in a spelling of its own
    for host in ["127.0.0.1", "127.1"] {
        let server = HttpServer::start(&["--host", host]);
        let body = initialize("2025-06-18").to_string();
        let status = |headers: &[(&str, &str)]| server.send("POST", headers, &body).status;
        assert_eq!(status(&[]), 200);
        // A page that pointed its own domain at 127.0.0.1 sends that domain as the host
        assert_eq!(status(&[("Host", "evil.example:80")]), 403);
        assert_eq!(status(&[("Origin", "http://evil.example")]), 403);
    }
}

#[test]
fn a_client_is_the_one_to_close_a_connection() {
    let server = HttpServer::start(&[]);
    let reply = server.send("GET", &[("Connection", "keep-alive")], "");
    assert_eq!(reply.headers["keep-alive"], "timeout=1800");
}

#[test]
fn a_port_that_is_taken_is_reported_in_one_line() {
    let taken = HttpServer::start(&[]);
    let port = taken.port.to_string();
    let reason = format!("Cannot listen on 127.0.0.1:{port}: address already in use\n");
    let expected = Ran {
        code: 1,
        stdout: String::new(),
        stderr: reason,
    };
    assert_eq!(cli(&["mcp", "--http", "--port", &port]), expected);
}

#[test]
fn calls_that_arrive_in_one_batch_take_their_turns_in_the_order_of_the_batch() {
    let (project, server) = (Dir::fixture(), HttpServer::start(&[]));
    // A batch is a message of the protocol version before 2025-06-18
    let version = "2025-03-26";
    let opened = server.post(None, &initialize(version));
    let session = opened.headers["mcp-session-id"].as_str();
    let headers = [
        ("Mcp-Session-Id", session),
        ("Mcp-Protocol-Version", version),
    ];
    let post = |messages: Value| server.send("POST", &headers, &messages.to_string());
    post(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let rename = renaming(project.root(), 6, "formatName", "formatTheName");
    let utils = json!({ "file": project.path("src/Utils.elm") });
    let rename = json!({ "action": "rename_function", "params": rename });
    let symbols = json!({ "action": "symbols", "params": utils });
    let batch = [calling(2, "elm", rename), calling(3, "elm", symbols)];
    let answers = post(batch.as_slice().into());
    assert_has(&answers.body, r"formatTheName \(function\)");
    assert_lacks(&answers.body, r"formatName \(function\)");
}

#[test]
fn a_server_that_only_reads_offers_one_tool_and_ends_when_it_is_told_to() {
    let (project, mut server) = (Dir::fixture(), HttpServer::start(&["--read-only"]));
    let opened = server.post(None, &initialize("2025-11-25"));
    let session = opened.headers["mcp-session-id"].as_str();
    let ask = |message: Value| {
        let mut answers = server.post(Some(session), &message).messages();
        answers.remove(&2).unwrap()["result"].take()
    };
    // A client listens for messages all the while
    let mut listening = server.open("GET", &[("Mcp-Session-Id", session)], "");
    let mut status = [0; 12];
    listening.read_exact(&mut status).unwrap();
    assert_eq!(&status, b"HTTP/1.1 200");

    let listed = ask(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let [tool] = &listed["tools"].as_array().unwrap()[..] else {
        panic!("{listed}")
    };
    assert_eq!(tool["name"], "elm_query");
    let description = tool["description"].as_str().unwrap();
    assert_lacks(description, r"\bformat\b|\brename\b");

    let types = json!({ "file_path": project.path("src/Types.elm") });
    let symbols = ask(calling(2, "elm_symbols", types.clone()));
    let text = symbols["content"][0]["text"].as_str().unwrap();
    assert_has(text, "Found 4 symbols");
    assert_eq!(ask(calling(2, "elm_format", types))["isError"], true);

    tell_to_end(&server.child);
    assert_eq!(end_of(&mut server.child).code(), Some(0));
}
