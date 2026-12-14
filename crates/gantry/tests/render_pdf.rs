//! `gantry render-pdf`: the hidden PDF helper answers over stdin and stdout.

use std::io::BufReader;
use std::process::{Command, Stdio};
use std::sync::Arc;

use preview_doc::pdf::tiny_pdf;
use preview_doc::pdf_wire::{Reply, Request, read_reply, write_request};

#[test]
fn render_pdf_loads_and_renders_a_page_then_exits_at_eof() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gantry"))
        .arg("render-pdf")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    assert!(matches!(read_reply(&mut stdout).unwrap(), Some(Reply::Hello { .. })));
    write_request(&mut stdin, &Request::Load(Arc::from(tiny_pdf()))).unwrap();
    assert_eq!(read_reply(&mut stdout).unwrap(), Some(Reply::Loaded(vec![(200.0, 100.0)])));
    write_request(&mut stdin, &Request::Render { id: 4, page: 0, width_px: 300 }).unwrap();
    match read_reply(&mut stdout).unwrap() {
        Some(Reply::Page { id: 4, bitmap }) => {
            assert_eq!(bitmap.width, 300);
            assert!(bitmap.rgba.chunks(4).any(|p| p[0] < 50), "the black rectangle is drawn");
        }
        other => panic!("unexpected {other:?}"),
    }
    drop(stdin);
    assert_eq!(read_reply(&mut stdout).unwrap(), None);
    assert!(child.wait().unwrap().success());
}
