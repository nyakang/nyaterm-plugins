#![cfg(target_os = "linux")]
mod support;
use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, PROTOCOL_VERSION, PhysicalRect, capability,
};
use std::path::Path;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, InputFocus, MapState, WindowClass};

#[test]
fn x11_child_obeys_visibility_bounds_and_focus() {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let screen = &conn.setup().roots[screen];
    let parent = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        parent,
        screen.root,
        0,
        0,
        800,
        600,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new(),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(parent).unwrap().check().unwrap();
    let mut helper = support::Helper::spawn_parent(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "x11-embed",
        parent.into(),
    );
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            url: "http://127.0.0.1:1/".into(),
            origin_url: "http://127.0.0.1:1/".into(),
            rect: PhysicalRect::new(10, 20, 400, 300),
            scale_milli: 1000,
        })
        .unwrap();
    wait(|| {
        helper.drain_events().iter().any(|event| {
            matches!(event, BrowserEvent::Ready { capabilities, .. }
                if capabilities.iter().any(|name| name == capability::FOCUS_RELEASE)
                && capabilities.iter().any(|name| name == capability::ACCELERATOR_POLICY))
        })
    });
    let children = conn.query_tree(parent).unwrap().reply().unwrap().children;
    assert_eq!(children.len(), 1);
    let child = children[0];
    assert_eq!(
        conn.get_window_attributes(child)
            .unwrap()
            .reply()
            .unwrap()
            .map_state,
        MapState::UNMAPPED
    );
    helper
        .send(BrowserCommand::SetSuspended { suspended: true })
        .unwrap();
    wait(|| {
        helper
            .drain_events()
            .iter()
            .any(|event| matches!(event, BrowserEvent::Suspended { suspended: false }))
    });
    helper
        .send(BrowserCommand::SetVisible { visible: true })
        .unwrap();
    helper
        .send(BrowserCommand::SetBounds {
            rect: PhysicalRect::new(30, 40, 500, 350),
        })
        .unwrap();
    wait(|| {
        let geometry = conn.get_geometry(child).unwrap().reply().unwrap();
        geometry.x == 30
            && geometry.y == 40
            && geometry.width == 500
            && geometry.height == 350
            && conn
                .get_window_attributes(child)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == MapState::VIEWABLE
    });
    helper.send(BrowserCommand::Focus).unwrap();
    wait(|| conn.get_input_focus().unwrap().reply().unwrap().focus == child);
    helper
        .send(BrowserCommand::SetVisible { visible: false })
        .unwrap();
    wait(|| {
        conn.get_window_attributes(child)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
            == MapState::UNMAPPED
    });
    // Quick switch restores visibility and focus in one command batch.
    helper
        .send(BrowserCommand::SetVisible { visible: true })
        .unwrap();
    helper.send(BrowserCommand::Focus).unwrap();
    wait(|| conn.get_input_focus().unwrap().reply().unwrap().focus == child);
    helper.send(BrowserCommand::Blur).unwrap();
    wait(|| conn.get_input_focus().unwrap().reply().unwrap().focus == parent);

    // A late release from an old pane must leave the new focus alone.
    conn.set_input_focus(InputFocus::PARENT, screen.root, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    helper.send(BrowserCommand::Blur).unwrap();
    helper.send(BrowserCommand::Ping { seq: 42 }).unwrap();
    wait(|| {
        helper
            .drain_events()
            .iter()
            .any(|event| matches!(event, BrowserEvent::Pong { seq: 42 }))
    });
    assert_eq!(
        conn.get_input_focus().unwrap().reply().unwrap().focus,
        screen.root
    );
    helper.send(BrowserCommand::Shutdown).unwrap();
    wait(|| !helper.poll_exit());
    conn.destroy_window(parent).unwrap().check().unwrap();
}

#[track_caller]
fn wait(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "native browser condition timed out"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_failed_load_never_reports_a_later_success_for_the_same_navigation() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    drop(listener);
    let helper = support::Helper::spawn(
        Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
        "load-failed",
    );
    helper
        .send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            url: url.clone(),
            origin_url: url,
            rect: PhysicalRect::new(0, 0, 400, 300),
            scale_milli: 1000,
        })
        .unwrap();
    let mut finishes = Vec::new();
    wait(|| {
        for event in helper.drain_events() {
            if let BrowserEvent::LoadingFinished {
                navigation,
                success,
                ..
            } = event
            {
                finishes.push((navigation, success));
            }
        }
        !finishes.is_empty()
    });
    helper.send(BrowserCommand::Ping { seq: 17 }).unwrap();
    wait(|| {
        let mut pong = false;
        for event in helper.drain_events() {
            match event {
                BrowserEvent::Pong { seq: 17 } => pong = true,
                BrowserEvent::LoadingFinished {
                    navigation,
                    success,
                    ..
                } => finishes.push((navigation, success)),
                _ => {}
            }
        }
        pong
    });
    assert_eq!(finishes.len(), 1);
    assert!(!finishes[0].1);
}
