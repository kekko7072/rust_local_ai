#![cfg(feature = "testing")]

use std::{
    ffi::{c_char, c_void, CStr, CString},
    sync::mpsc::{channel, Receiver, Sender},
    time::Duration,
};

use rust_local_ai_bridge::{ula_abi_version, ula_call, ula_string_free, Bridge, Event};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(10);

fn start(bridge: &Bridge, request: Value) -> Receiver<Event> {
    let (sender, receiver) = channel();
    bridge.call(&request.to_string(), move |event| {
        let _ = sender.send(event);
    });
    receiver
}

fn call(bridge: &Bridge, request: Value) -> Result<Value, String> {
    match start(bridge, request).recv_timeout(TIMEOUT).unwrap() {
        Event::Done(value) => Ok(value),
        Event::Error(error) => Err(error.code.to_owned()),
        Event::Chunk(chunk) => panic!("unexpected chunk {chunk:?}"),
    }
}

fn session(bridge: &Bridge) -> (Value, Value) {
    let model = call(bridge, json!({"method": "open_model", "backend": "fake"})).unwrap();
    let model = model["model"].clone();
    let session = call(bridge, json!({"method": "open_session", "model": model})).unwrap();
    (model, session["session"].clone())
}

#[test]
fn a_conversation_from_open_to_close() {
    let bridge = Bridge::new().unwrap();
    let (model, session) = session(&bridge);

    let status = call(&bridge, json!({"method": "status", "model": model})).unwrap();
    assert_eq!(status["backend"]["kind"], "fake");
    assert_eq!(status["availability"]["available"], true);
    assert_eq!(status["capabilities"]["streaming"], true);

    call(
        &bridge,
        json!({"method": "add", "session": session, "text": "hello "}),
    )
    .unwrap();
    let reply = call(
        &bridge,
        json!({"method": "generate", "session": session, "prompt": "wörld"}),
    )
    .unwrap();
    assert_eq!(reply["text"], "hello wörld");
    let tokens = call(
        &bridge,
        json!({"method": "count_tokens", "session": session, "text": "a b c"}),
    );
    assert_eq!(tokens.unwrap()["tokens"], 3);

    // Nothing is running, so there is nothing to cancel.
    let cancel = json!({"method": "cancel", "session": session});
    assert_eq!(call(&bridge, cancel).unwrap()["cancelled"], false);

    let close = json!({"method": "close_session", "session": session});
    call(&bridge, close.clone()).unwrap();
    call(&bridge, close).expect("closing twice is fine");
    let after = json!({"method": "generate", "session": session, "prompt": "x"});
    assert_eq!(call(&bridge, after).unwrap_err(), "session_closed");

    call(&bridge, json!({"method": "close_model", "model": model})).unwrap();
    let after = json!({"method": "open_session", "model": model});
    assert_eq!(call(&bridge, after).unwrap_err(), "model_closed");
}

#[test]
fn mistakes_are_reported() {
    let bridge = Bridge::new().unwrap();
    let (_, session) = session(&bridge);
    for request in [
        json!({"method": "nope"}),
        json!({"method": "generate", "session": session, "config": {"top_k": 4}}),
        json!({"method": "generate", "session": session, "config": {"temperature": -1.0}}),
        json!({"method": "open_model", "model": "ignored"}),
        json!({"method": "open_model", "backend": "openai_compatible"}),
        json!({"method": "open_model", "backend": "openai_compatible",
               "base_url": "http://example.com/v1"}),
    ] {
        assert_eq!(
            call(&bridge, request.clone()).unwrap_err(),
            "invalid_config",
            "{request}"
        );
    }
}

/// A server that sends one streamed delta and then stalls.
fn stalling_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                if buffer[..read].starts_with(b"GET") {
                    let body = r#"{"data":[{"id":"m"}]}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    return;
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Connection: close\r\n\r\n\
                     data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}\n\n"
                );
                let _ = stream.flush();
                // Returns when the client hangs up.
                while matches!(stream.read(&mut buffer), Ok(n) if n > 0) {}
            });
        }
    });
    url
}

#[test]
fn a_running_turn_is_exclusive_cancellable_and_closable() {
    let bridge = Bridge::new().unwrap();
    let model = call(
        &bridge,
        json!({"method": "open_model", "backend": "openai_compatible",
               "base_url": stalling_server()}),
    )
    .unwrap();
    let session = call(
        &bridge,
        json!({"method": "open_session", "model": model["model"]}),
    )
    .unwrap()["session"]
        .clone();
    let turn = json!({"method": "stream", "session": session, "prompt": "go"});

    let events = start(&bridge, turn.clone());
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        Event::Chunk("hi".into())
    );
    assert_eq!(call(&bridge, turn.clone()).unwrap_err(), "session_busy");
    let cancel = json!({"method": "cancel", "session": session});
    assert_eq!(call(&bridge, cancel.clone()).unwrap()["cancelled"], true);
    let ended = events.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(ended, Event::Error(ref e) if e.code == "cancelled"));

    // A cancel sent straight after the request must not be lost, and the
    // session must be free again as soon as the turn has reported its end.
    for _ in 0..20 {
        let events = start(&bridge, turn.clone());
        call(&bridge, cancel.clone()).unwrap();
        let ended = events.iter().last().unwrap();
        assert!(
            matches!(ended, Event::Error(ref e) if e.code == "cancelled"),
            "{ended:?}"
        );
    }

    let events = start(&bridge, turn);
    call(
        &bridge,
        json!({"method": "close_session", "session": session}),
    )
    .unwrap();
    let ended = events.iter().last().unwrap();
    assert!(matches!(ended, Event::Error(ref e) if e.code == "cancelled"));
}

extern "C" fn forward(context: *mut c_void, kind: i32, value: *mut c_char) {
    let sender = unsafe { &*(context as *const Sender<(i32, String)>) };
    let text = unsafe { CStr::from_ptr(value) }
        .to_str()
        .unwrap()
        .to_owned();
    unsafe { ula_string_free(value) };
    sender.send((kind, text)).unwrap();
}

#[test]
fn the_c_abi_round_trips() {
    assert_eq!(ula_abi_version(), 1);
    let (sender, receiver) = channel();
    let context = &sender as *const Sender<(i32, String)> as *mut c_void;
    let request = CString::new(r#"{"method":"open_model","backend":"fake"}"#).unwrap();
    unsafe { ula_call(request.as_ptr(), forward, context) };
    let (kind, value): (i32, String) = receiver.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(kind, 0);
    assert!(value.contains("model"));
    unsafe { ula_call(std::ptr::null(), forward, context) };
    let (kind, value) = receiver.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(kind, 1);
    assert!(value.contains("invalid_config"));
    unsafe { ula_string_free(std::ptr::null_mut()) };
}

/// `cargo test -p rust_local_ai_bridge --features testing -- --ignored`
#[test]
#[ignore = "requires a ready system model"]
fn the_system_model_answers_and_cancels() {
    let bridge = Bridge::new().unwrap();
    let model = call(&bridge, json!({"method": "open_model"})).unwrap()["model"].clone();
    let session = call(
        &bridge,
        json!({"method": "open_session", "model": model, "instructions": "Be brief."}),
    )
    .unwrap()["session"]
        .clone();
    let turn = |prompt: &str, method: &str| json!({"method": method, "session": session, "prompt": prompt});
    let events: Vec<_> = start(&bridge, turn("Why is the sky blue?", "stream"))
        .iter()
        .collect();
    assert!(events.len() > 2, "{events:?}");
    assert_eq!(events.last(), Some(&Event::Done(Value::Null)));

    let events = start(
        &bridge,
        turn("Write a long story about the sea.", "generate"),
    );
    call(&bridge, json!({"method": "cancel", "session": session})).unwrap();
    let ended = events.iter().last().unwrap();
    assert!(
        matches!(ended, Event::Error(ref e) if e.code == "cancelled"),
        "{ended:?}"
    );
    let reply = call(&bridge, turn("Reply with: ok", "generate")).unwrap();
    assert!(!reply["text"].as_str().unwrap().is_empty());
}
