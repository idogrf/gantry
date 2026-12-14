//! The wire protocol between Gantry and its PDF helper (`gantry render-pdf`), and the helper's loop.
//!
//! A frame is a `u32` little-endian body length, then the body: a `u8` tag and the fields. Integers are
//! little-endian, `f32` is its little-endian bytes, a string is a `u32` length and UTF-8. A body over
//! [`MAX_FRAME`] is an error, so a bad frame never makes a huge allocation.
//!
//! Requests: `1 Load` (the PDF bytes), `2 Render` (`u64` id, `u32` page, `u32` width).
//! Replies: `1 Hello` (string version, string commit), `2 Loaded` (`u32` count, then `f32` width and `f32` height
//! per page), `3 LoadFailed` (`u8` 0 = encrypted, or 1 = broken then a string), `4 Page` (`u64` id, `u32` width,
//! `u32` height, the RGBA bytes), `5 PageFailed` (`u64` id, string reason).

use std::io::{self, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crate::pdf::{Bitmap, LoadError, MAX_PAGE_PIXELS, MAX_PAGE_SIDE, MAX_PAGES, PdfDoc};

/// The answer to a document with more than [`MAX_PAGES`] pages.
pub const TOO_MANY_PAGES: &str = "This PDF has too many pages.";

/// The largest frame body accepted, in bytes.
pub const MAX_FRAME: u32 = 600 * 1024 * 1024;

/// What the GUI asks the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Open this document, replacing any earlier one.
    Load(Arc<[u8]>),
    /// Render a page of the loaded document.
    Render {
        /// Echoed in the answer.
        id: u64,
        /// 0-based page number.
        page: u32,
        /// Wanted width in pixels.
        width_px: u32,
    },
}

/// Why a load failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadFailure {
    /// The file needs a password.
    Encrypted,
    /// The file is damaged or not a PDF.
    Broken(String),
}

/// What the helper answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// First message: the helper's build.
    Hello {
        /// The helper's version.
        version: String,
        /// The helper's commit.
        commit: String,
    },
    /// The document opened; every page's size in points.
    Loaded(Vec<(f32, f32)>),
    /// The document did not open.
    LoadFailed(LoadFailure),
    /// A rendered page.
    Page {
        /// The request's id.
        id: u64,
        /// The pixels.
        bitmap: Bitmap,
    },
    /// A page that could not be rendered.
    PageFailed {
        /// The request's id.
        id: u64,
        /// What went wrong.
        reason: String,
    },
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn write_frame(w: &mut impl Write, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
    let len = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    let len = u32::try_from(len).ok().filter(|l| *l <= MAX_FRAME).ok_or_else(|| bad("frame too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&[tag])?;
    for p in parts {
        w.write_all(p)?;
    }
    Ok(())
}

/// Read one frame body; `None` at a clean end of input before a header.
fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(header);
    if len == 0 || len > MAX_FRAME {
        return Err(bad("bad frame length"));
    }
    // `take` grows the buffer as bytes arrive, so a lying header cannot reserve its whole length.
    let mut body = Vec::new();
    r.take(u64::from(len)).read_to_end(&mut body)?;
    if body.len() != len as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(body))
}

/// Field reader over one frame body.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(bad("frame too short"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().expect("8 bytes")))
    }

    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_le_bytes(self.bytes(4)?.try_into().expect("4 bytes")))
    }

    fn string(&mut self) -> io::Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.bytes(n)?.to_vec()).map_err(|_| bad("string is not UTF-8"))
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }

    fn end(&self) -> io::Result<()> {
        if self.0.is_empty() { Ok(()) } else { Err(bad("trailing bytes in frame")) }
    }
}

fn string_parts(s: &str) -> ([u8; 4], &[u8]) {
    ((s.len() as u32).to_le_bytes(), s.as_bytes())
}

/// Write one request.
///
/// # Errors
///
/// A write error, or a body over [`MAX_FRAME`].
pub fn write_request(w: &mut impl Write, r: &Request) -> io::Result<()> {
    match r {
        Request::Load(bytes) => write_frame(w, 1, &[bytes]),
        Request::Render { id, page, width_px } => {
            write_frame(w, 2, &[&id.to_le_bytes(), &page.to_le_bytes(), &width_px.to_le_bytes()])
        }
    }
}

/// Read one request; `None` at a clean end of input.
///
/// # Errors
///
/// A read error, a truncated or oversized frame, or a body that does not parse.
pub fn read_request(r: &mut impl Read) -> io::Result<Option<Request>> {
    let Some(body) = read_frame(r)? else { return Ok(None) };
    let mut f = Fields(&body);
    let request = match f.u8()? {
        1 => Request::Load(Arc::from(f.rest())),
        2 => Request::Render { id: f.u64()?, page: f.u32()?, width_px: f.u32()? },
        _ => return Err(bad("unknown request")),
    };
    f.end()?;
    Ok(Some(request))
}

/// Write one reply.
///
/// # Errors
///
/// A write error, or a body over [`MAX_FRAME`].
pub fn write_reply(w: &mut impl Write, r: &Reply) -> io::Result<()> {
    match r {
        Reply::Hello { version, commit } => {
            let (vl, vb) = string_parts(version);
            let (cl, cb) = string_parts(commit);
            write_frame(w, 1, &[&vl, vb, &cl, cb])
        }
        Reply::Loaded(sizes) => {
            let mut body = (sizes.len() as u32).to_le_bytes().to_vec();
            for (pw, ph) in sizes {
                body.extend_from_slice(&pw.to_le_bytes());
                body.extend_from_slice(&ph.to_le_bytes());
            }
            write_frame(w, 2, &[&body])
        }
        Reply::LoadFailed(LoadFailure::Encrypted) => write_frame(w, 3, &[&[0]]),
        Reply::LoadFailed(LoadFailure::Broken(why)) => {
            let (l, b) = string_parts(why);
            write_frame(w, 3, &[&[1], &l, b])
        }
        Reply::Page { id, bitmap } => write_frame(
            w,
            4,
            &[&id.to_le_bytes(), &bitmap.width.to_le_bytes(), &bitmap.height.to_le_bytes(), &bitmap.rgba],
        ),
        Reply::PageFailed { id, reason } => {
            let (l, b) = string_parts(reason);
            write_frame(w, 5, &[&id.to_le_bytes(), &l, b])
        }
    }
}

/// Read one reply; `None` at a clean end of input.
///
/// # Errors
///
/// A read error, a truncated or oversized frame, or a body that does not parse.
pub fn read_reply(r: &mut impl Read) -> io::Result<Option<Reply>> {
    let Some(body) = read_frame(r)? else { return Ok(None) };
    let mut f = Fields(&body);
    let reply = match f.u8()? {
        1 => Reply::Hello { version: f.string()?, commit: f.string()? },
        2 => {
            let n = f.u32()? as usize;
            if n > MAX_PAGES {
                return Err(bad("more pages than the helper may load"));
            }
            if f.0.len() != n.checked_mul(8).ok_or_else(|| bad("bad page count"))? {
                return Err(bad("page count does not match the frame"));
            }
            Reply::Loaded((0..n).map(|_| Ok((f.f32()?, f.f32()?))).collect::<io::Result<_>>()?)
        }
        3 => match f.u8()? {
            0 => Reply::LoadFailed(LoadFailure::Encrypted),
            1 => Reply::LoadFailed(LoadFailure::Broken(f.string()?)),
            _ => return Err(bad("unknown load failure")),
        },
        4 => {
            let (id, width, height) = (f.u64()?, f.u32()?, f.u32()?);
            let rgba = f.rest().to_vec();
            let pixels = u64::from(width) * u64::from(height);
            if width > MAX_PAGE_SIDE || height > MAX_PAGE_SIDE || pixels > MAX_PAGE_PIXELS {
                return Err(bad("bitmap is larger than the helper may make"));
            }
            if pixels.checked_mul(4) != Some(rgba.len() as u64) {
                return Err(bad("bitmap size does not match its pixels"));
            }
            Reply::Page { id, bitmap: Bitmap { width, height, rgba } }
        }
        5 => Reply::PageFailed { id: f.u64()?, reason: f.string()? },
        _ => return Err(bad("unknown reply")),
    };
    f.end()?;
    Ok(Some(reply))
}

/// Run the helper: say hello, then answer requests one at a time until the input ends.
///
/// A panic while loading or rendering is answered as a failure and the loop goes on.
///
/// # Errors
///
/// A read or write error, or a frame that does not parse.
pub fn serve(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let hello = Reply::Hello { version: protocol::build::VERSION.into(), commit: protocol::build::COMMIT.into() };
    write_reply(&mut output, &hello)?;
    output.flush()?;
    let mut doc: Option<PdfDoc> = None;
    while let Some(request) = read_request(&mut input)? {
        let reply = match request {
            Request::Load(bytes) => match catch_unwind(AssertUnwindSafe(|| PdfDoc::load(bytes))) {
                Ok(Ok(loaded)) => {
                    let sizes = loaded.page_sizes();
                    if sizes.len() > MAX_PAGES {
                        doc = None;
                        Reply::LoadFailed(LoadFailure::Broken(TOO_MANY_PAGES.into()))
                    } else {
                        doc = Some(loaded);
                        Reply::Loaded(sizes)
                    }
                }
                Ok(Err(LoadError::Encrypted)) => {
                    doc = None;
                    Reply::LoadFailed(LoadFailure::Encrypted)
                }
                Ok(Err(LoadError::Broken(why))) => {
                    doc = None;
                    Reply::LoadFailed(LoadFailure::Broken(why))
                }
                Err(_) => {
                    doc = None;
                    Reply::LoadFailed(LoadFailure::Broken("renderer crashed".into()))
                }
            },
            Request::Render { id, page, width_px } => match &doc {
                None => Reply::PageFailed { id, reason: "no document is loaded".into() },
                Some(d) => match catch_unwind(AssertUnwindSafe(|| d.render(page as usize, width_px))) {
                    Ok(Ok(bitmap)) => Reply::Page { id, bitmap },
                    Ok(Err(reason)) => Reply::PageFailed { id, reason },
                    Err(_) => Reply::PageFailed { id, reason: "renderer crashed".into() },
                },
            },
        };
        write_reply(&mut output, &reply)?;
        output.flush()?;
    }
    Ok(())
}

/// Cap the helper's address space at 2 GiB and have it killed when Gantry dies (Linux; errors ignored). Other
/// systems: nothing.
pub fn limit_memory() {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Resource, Rlimit, Signal, set_parent_process_death_signal, setrlimit};
        const LIMIT: u64 = 2 * 1024 * 1024 * 1024;
        let _ = setrlimit(Resource::As, Rlimit { current: Some(LIMIT), maximum: Some(LIMIT) });
        // A helper stuck in a render would otherwise outlive a Gantry that died.
        let _ = set_parent_process_death_signal(Some(Signal::KILL));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::pdf::{Bitmap, tiny_pdf};

    fn requests() -> Vec<Request> {
        vec![
            Request::Load(Arc::from(vec![1u8, 2, 3, 255])),
            Request::Load(Arc::from(Vec::<u8>::new())),
            Request::Render { id: u64::MAX - 1, page: 12, width_px: 800 },
        ]
    }

    fn replies() -> Vec<Reply> {
        vec![
            Reply::Hello { version: "0.16.0".into(), commit: "abc1234".into() },
            Reply::Loaded(vec![(200.0, 100.0), (595.5, 842.25)]),
            Reply::Loaded(Vec::new()),
            Reply::LoadFailed(LoadFailure::Encrypted),
            Reply::LoadFailed(LoadFailure::Broken("bad \u{5d0} file".into())),
            Reply::Page { id: 9, bitmap: Bitmap { width: 2, height: 1, rgba: vec![1, 2, 3, 255, 4, 5, 6, 255] } },
            Reply::PageFailed { id: 3, reason: "no such page".into() },
        ]
    }

    #[test]
    fn request_round_trip() {
        let mut buf = Vec::new();
        for r in requests() {
            write_request(&mut buf, &r).unwrap();
        }
        let mut cur = buf.as_slice();
        for r in requests() {
            assert_eq!(read_request(&mut cur).unwrap(), Some(r));
        }
        assert_eq!(read_request(&mut cur).unwrap(), None);
    }

    #[test]
    fn reply_round_trip() {
        let mut buf = Vec::new();
        for r in replies() {
            write_reply(&mut buf, &r).unwrap();
        }
        let mut cur = buf.as_slice();
        for r in replies() {
            assert_eq!(read_reply(&mut cur).unwrap(), Some(r));
        }
        assert_eq!(read_reply(&mut cur).unwrap(), None);
    }

    #[test]
    fn oversized_frame_is_an_error() {
        let header = (1024u32 * 1024 * 1024).to_le_bytes();
        assert!(read_request(&mut header.as_slice()).is_err());
        assert!(read_reply(&mut header.as_slice()).is_err());
    }

    #[test]
    fn truncated_frame_is_an_error() {
        let mut buf = Vec::new();
        write_request(&mut buf, &Request::Render { id: 1, page: 0, width_px: 10 }).unwrap();
        buf.pop();
        assert!(read_request(&mut buf.as_slice()).is_err());
        assert!(read_request(&mut &buf[..2]).is_err());
    }

    fn run(reqs: &[Request]) -> Vec<Reply> {
        let mut input = Vec::new();
        for r in reqs {
            write_request(&mut input, r).unwrap();
        }
        let mut output = Vec::new();
        serve(input.as_slice(), &mut output).unwrap();
        let mut cur = output.as_slice();
        let mut out = Vec::new();
        while let Some(r) = read_reply(&mut cur).unwrap() {
            out.push(r);
        }
        out
    }

    #[test]
    fn serve_says_hello_then_answers() {
        let replies = run(&[Request::Load(Arc::from(tiny_pdf())), Request::Render { id: 7, page: 0, width_px: 100 }]);
        assert_eq!(replies.len(), 3);
        assert_eq!(
            replies[0],
            Reply::Hello { version: protocol::build::VERSION.into(), commit: protocol::build::COMMIT.into() }
        );
        assert_eq!(replies[1], Reply::Loaded(vec![(200.0, 100.0)]));
        match &replies[2] {
            Reply::Page { id: 7, bitmap } => {
                assert_eq!(bitmap.width, 100);
                assert_eq!(bitmap.rgba.len(), (bitmap.width * bitmap.height * 4) as usize);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    fn page_frame(width: u32, height: u32, pixels: usize) -> Vec<u8> {
        let mut body = vec![4u8];
        body.extend_from_slice(&1u64.to_le_bytes());
        body.extend_from_slice(&width.to_le_bytes());
        body.extend_from_slice(&height.to_le_bytes());
        body.extend(std::iter::repeat_n(0u8, pixels));
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend(body);
        frame
    }

    #[test]
    fn oversized_page_reply_is_an_error() {
        let huge = page_frame(1 << 31, 1 << 31, 0);
        assert!(read_reply(&mut huge.as_slice()).is_err());
        let wide = page_frame(MAX_PAGE_SIDE + 1, 1, (MAX_PAGE_SIDE as usize + 1) * 4);
        assert!(read_reply(&mut wide.as_slice()).is_err());
        let ok = page_frame(MAX_PAGE_SIDE, 1, MAX_PAGE_SIDE as usize * 4);
        assert!(matches!(read_reply(&mut ok.as_slice()), Ok(Some(Reply::Page { .. }))));
    }

    /// A PDF of `n` empty 10x10 pt pages.
    fn pdf_with_pages(n: usize) -> Vec<u8> {
        let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", i + 3)).collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")),
        ];
        objects.extend((0..n).map(|_| "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>".to_string()));
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
        );
        out
    }

    #[test]
    fn too_many_pages_is_broken() {
        let replies = run(&[Request::Load(Arc::from(pdf_with_pages(MAX_PAGES + 1)))]);
        assert_eq!(replies[1], Reply::LoadFailed(LoadFailure::Broken(TOO_MANY_PAGES.into())));
        let replies = run(&[Request::Load(Arc::from(pdf_with_pages(3)))]);
        assert_eq!(replies[1], Reply::Loaded(vec![(10.0, 10.0); 3]));
    }

    #[test]
    fn loaded_reply_over_the_page_cap_is_an_error() {
        let frame = |n: usize| {
            let mut body = vec![2u8];
            body.extend_from_slice(&(n as u32).to_le_bytes());
            for _ in 0..n {
                body.extend_from_slice(&1f32.to_le_bytes());
                body.extend_from_slice(&1f32.to_le_bytes());
            }
            let mut frame = (body.len() as u32).to_le_bytes().to_vec();
            frame.extend(body);
            frame
        };
        let err = read_reply(&mut frame(MAX_PAGES + 1).as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            matches!(read_reply(&mut frame(MAX_PAGES).as_slice()), Ok(Some(Reply::Loaded(s))) if s.len() == MAX_PAGES)
        );
    }

    #[test]
    fn render_before_load_fails() {
        let replies = run(&[Request::Render { id: 5, page: 0, width_px: 100 }]);
        assert_eq!(replies.len(), 2);
        assert!(matches!(&replies[1], Reply::PageFailed { id: 5, .. }));
    }

    #[test]
    fn broken_load_answers_broken() {
        let replies = run(&[Request::Load(Arc::from(b"not a pdf".to_vec()))]);
        assert_eq!(replies.len(), 2);
        assert!(matches!(&replies[1], Reply::LoadFailed(LoadFailure::Broken(_))));
    }
}
