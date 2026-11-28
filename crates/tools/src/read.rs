//! `read`: stream a text file, numbering each line from an offset.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use bytes::Bytes;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use reagent_agent::tool::{
    EffectClass, Effects, Identity, Object, Repaired, Seen, Tool, ToolOutput, parse_args,
};
use reagent_ai::{Image, ImageType, Text, ToolSpec};

use crate::blocking;
use crate::repair::{Kind, Touched};
use crate::resolve;

/// Bytes read from the start of a file to decide whether it is binary.
const BINARY_PROBE: usize = 8 * 1024;
/// Bytes buffered around the file: skipping `offset` lines costs one read per
/// buffer, not one per 8 KB.
const READ_BUF: usize = 64 * 1024;
/// Each line is cut at this many bytes, with a trailing mark.
const LINE_CAP: usize = 2000;
const DEFAULT_LIMIT: usize = 2000;
/// The most bytes one read returns, so one large file does not fill the
/// context of every later turn.
const BYTE_CAP: usize = 32 * 1024;
/// The largest image file a read prepares, in bytes: an image is held whole so
/// `prepare` can take its buffer without a copy.
const IMAGE_CAP: u64 = 64 * 1024 * 1024;

/// Arguments for one `read` call.
#[derive(Debug, Deserialize)]
pub struct Args<'a> {
    #[serde(borrow)]
    path: Cow<'a, str>,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Reads a slice of a file's lines, numbered from `offset`.
#[derive(Debug)]
pub struct Read {
    spec: ToolSpec,
    working_dir: PathBuf,
    touched: Touched,
}

impl Read {
    /// Builds the tool for the given working directory.
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self {
            spec: spec(),
            working_dir: working_dir.into(),
            touched: Touched::default(),
        }
    }

    /// Shares `touched`, the files the run's file tools read or changed,
    /// which a repaired call may use.
    pub fn with_touched(mut self, touched: Touched) -> Self {
        self.touched = touched;
        self
    }

    async fn run_inner(&self, args: &Args<'_>) -> Result<ReadOut, String> {
        let offset = args.offset.unwrap_or(1).max(1) as u64;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
        if limit == 0 {
            return Err("invalid arguments: limit must be at least 1".into());
        }
        let path = resolve(&self.working_dir, &args.path)?;
        let loaded = blocking::run(move || read_file(path, offset, limit)).await?;
        // On unix the identity is the device and inode already in the metadata
        // the job returned, so it costs no syscall and no allocation.
        let key = Identity::new(&loaded.metadata, &loaded.path).await;
        let size = loaded.metadata.len();
        let modified = loaded.metadata.modified().ok();
        let seen = loaded.shown.map(|shown| Seen {
            path: Text::from(args.path.as_ref()),
            key,
            start: shown.start,
            end: shown.end,
            size,
            modified,
            cut: shown.cut,
        });
        Ok(ReadOut {
            text: loaded.text,
            seen,
            object: loaded.object,
            images: loaded.images,
        })
    }
}

/// The file work of one read, in the one blocking job it runs in: the open,
/// the metadata, the probe and every line it prints.
#[expect(clippy::disallowed_types, reason = "runs inside spawn_blocking")]
fn read_file(path: PathBuf, offset: u64, limit: usize) -> Result<Loaded, String> {
    let failed = |error: io::Error| format!("cannot read {}: {error}", path.display());
    let mut file = std::fs::File::open(&path).map_err(|error| open_error(&path, &error))?;
    // The size and the modified time, which the re-read note keeps, come from
    // the open handle's own metadata: they name the file this read saw.
    let metadata = file.metadata().map_err(failed)?;
    if reagent_config::guarded::holds_secrets(&metadata) {
        return Err(reagent_config::guarded::refusal(&path));
    }
    let size = metadata.len();
    let mut probe = [0_u8; BINARY_PROBE];
    let probe_len = file.read(&mut probe).map_err(failed)?;
    // An image is not text and a model can take it: the whole file is read and
    // prepared here, in the job that already opened it, with no extra copy of
    // its bytes. `offset` and `limit` name lines, so they do not apply.
    if reagent_image::sniff(&probe[..probe_len]).is_some() {
        return read_image(path, file, metadata, &probe[..probe_len]);
    }
    if probe[..probe_len].contains(&0) {
        return Err(format!(
            "{} is a binary file; read only text files",
            path.display()
        ));
    }
    // The probe bytes are the start of the file, so the reader takes them
    // from the slice already in hand instead of seeking back for them.
    // When the probe holds every byte the file has, the read needs no
    // read-ahead buffer. A short read alone proves no end of file (NFS and
    // FUSE return them), so the probe must match the file's size.
    let whole = metadata.is_file() && probe_len as u64 == size;
    let mut held: &[u8] = &probe[..probe_len];
    let mut reader;
    let source: &mut dyn BufRead = if whole {
        &mut held
    } else {
        reader = BufReader::with_capacity(READ_BUF, (&probe[..probe_len]).chain(file));
        &mut reader
    };
    let mut lines = Lines::new(source, whole.then_some(probe_len as u64));

    let mut number: u64 = 1;
    while number < offset {
        if !lines.skip().map_err(failed)? {
            break;
        }
        number += 1;
    }

    let mut out = String::with_capacity(out_capacity(size));
    let mut printed = 0;
    while printed < limit && out.len() < BYTE_CAP {
        if !lines.push_next(&mut out, number).map_err(failed)? {
            break;
        }
        number += 1;
        printed += 1;
    }
    if printed == 0 {
        let text = match number - 1 {
            0 => format!("{} is empty", path.display()),
            shown => format!(
                "{} has {shown} line(s); offset={offset} is past the end",
                path.display()
            ),
        };
        return Ok(Loaded {
            path,
            metadata,
            text,
            shown: None,
            object: read_object(offset, offset.saturating_sub(1), None),
            images: Vec::new(),
        });
    }
    let more = lines.has_more().map_err(failed)?;
    if more {
        let rest = size.saturating_sub(lines.consumed);
        out.push_str(&format!("[{rest} more bytes; use offset={number}]\n"));
    }
    let end = number - 1;
    let object = read_object(offset, end, more.then_some(number));
    Ok(Loaded {
        path,
        metadata,
        text: out,
        shown: Some(Shown {
            start: offset,
            end,
            cut: lines.cut,
        }),
        object,
        images: Vec::new(),
    })
}

/// Reads and prepares one image in the job that already opened it. The file
/// lands in one buffer that `prepare` takes as `Bytes`, so its bytes are not
/// copied again until the base64 text, which is the one copy kept.
#[expect(clippy::disallowed_types, reason = "runs inside spawn_blocking")]
fn read_image(
    path: PathBuf,
    file: std::fs::File,
    metadata: std::fs::Metadata,
    probe: &[u8],
) -> Result<Loaded, String> {
    let (image, text) = prepare_file(&path, file, metadata.len(), probe)?;
    let mut object = Object::new(serde_json::Map::new());
    object.fields.insert("width".into(), image.width.into());
    object.fields.insert("height".into(), image.height.into());
    Ok(Loaded {
        path,
        metadata,
        text,
        shown: None,
        object,
        images: vec![image],
    })
}

/// The image `path` holds, prepared for a model, with its note line, or
/// `None` when the path is missing, is not a regular file or is not an image.
///
/// This is the file work of one `@path` word, for a caller that already runs
/// in a blocking job.
#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "runs inside spawn_blocking"
)]
pub fn image_file(path: &Path) -> Result<Option<(Image, String)>, String> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Ok(None);
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return Ok(None);
    };
    // Only the start of the file is read to decide, so a large text file is
    // not read whole to find out that it is not an image.
    let mut probe = [0_u8; IMAGE_PROBE];
    let Ok(probe_len) = file.read(&mut probe) else {
        return Ok(None);
    };
    if reagent_image::sniff(&probe[..probe_len]).is_none() {
        return Ok(None);
    }
    prepare_file(path, file, metadata.len(), &probe[..probe_len]).map(Some)
}

/// Bytes of a file's start that decide whether it is an image.
const IMAGE_PROBE: usize = 64;

/// Reads the rest of an image file after its `probe` and prepares it: the
/// image as base64 and its note line, `[image WxH]` or the crate's note.
#[expect(clippy::disallowed_types, reason = "runs inside spawn_blocking")]
fn prepare_file(
    path: &Path,
    file: std::fs::File,
    size: u64,
    probe: &[u8],
) -> Result<(Image, String), String> {
    if size > IMAGE_CAP {
        return Err(format!(
            "{} is an image of {size} bytes; an image file is at most 64 MiB",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    bytes.extend_from_slice(probe);
    // A file that grew after its size was read is still cut at the cap.
    let left = (IMAGE_CAP + 1).saturating_sub(probe.len() as u64);
    file.take(left)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > IMAGE_CAP {
        return Err(format!(
            "{} grew past 64 MiB while it was read",
            path.display()
        ));
    }
    let prepared = reagent_image::prepare(Bytes::from(bytes), &reagent_image::Limits::default())
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    // The one copy of the image kept is its base64 text; every turn and every
    // wire write this same text.
    let data: Text = base64::engine::general_purpose::STANDARD
        .encode(&prepared.data)
        .into();
    let text = match prepared.note {
        Some(note) => note,
        None => format!("[image {}x{}]", prepared.width, prepared.height),
    };
    let image = Image {
        media_type: image_type(prepared.format),
        width: prepared.width,
        height: prepared.height,
        data,
    };
    Ok((image, text))
}

/// The model image type of a prepared format. `prepare` returns only the four
/// formats a model takes; anything else is encoded as PNG or JPEG.
fn image_type(format: reagent_image::Format) -> ImageType {
    match format {
        reagent_image::Format::Png => ImageType::Png,
        reagent_image::Format::Gif => ImageType::Gif,
        reagent_image::Format::Webp => ImageType::Webp,
        _ => ImageType::Jpeg,
    }
}

/// What the job of one read produced: the file it opened and the state it saw,
/// the text for the model, the lines it showed, the images it prepared, and the
/// object a script reads.
struct Loaded {
    path: PathBuf,
    metadata: std::fs::Metadata,
    text: String,
    shown: Option<Shown>,
    object: Object,
    images: Vec<Image>,
}

/// The lines one read showed.
struct Shown {
    start: u64,
    end: u64,
    cut: bool,
}

/// What one read produced: the text for the model, the lines it showed, the
/// images of an image file, and the object a script reads in place of the text.
struct ReadOut {
    text: String,
    seen: Option<Seen>,
    object: Object,
    images: Vec<Image>,
}

/// The object a script reads for the lines `start..=end`, with `next` when the
/// read stopped before the end of the file.
fn read_object(start: u64, end: u64, next: Option<u64>) -> Object {
    let mut object = Object::new(serde_json::Map::new()).numbered();
    object.fields.insert("start".into(), start.into());
    object.fields.insert("end".into(), end.into());
    if let Some(next) = next {
        object.fields.insert("next_offset".into(), next.into());
    }
    object
}

impl Tool for Read {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn main_arg(&self) -> Option<&'static str> {
        Some("path")
    }

    fn repair<'a>(
        &'a self,
        args: &'a str,
    ) -> Option<futures_util::future::BoxFuture<'a, Repaired>> {
        crate::repair::repair(Kind::Read, &self.working_dir, &self.touched, args)
    }

    fn effects(&self, args: &str) -> Effects {
        let Ok(arguments) = parse_args::<Args<'_>>(args) else {
            return Effects::default();
        };
        let Ok(path) = resolve(&self.working_dir, &arguments.path) else {
            return Effects::default();
        };
        Effects {
            reads: vec![path],
            ..Effects::default()
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Read
    }

    fn returns(&self) -> &'static str {
        "{output, start, end, next_offset?}"
    }

    fn run<'a>(
        &'a self,
        args: &'a str,
        cancel: &'a CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let arguments = match parse_args::<Args<'a>>(args) {
                Ok(arguments) => arguments,
                Err(output) => return output,
            };
            // Cancel first: an unbiased select let a fast read win over a
            // token that was already cancelled.
            tokio::select! {
                biased;
                () = cancel.cancelled() => ToolOutput::error("cancelled"),
                result = self.run_inner(&arguments) => match result {
                    Ok(out) => {
                        self.touched.note(&self.working_dir, Path::new(arguments.path.as_ref()));
                        let output = ToolOutput::ok(out.text)
                            .with_object(out.object)
                            .with_images(out.images);
                        match out.seen {
                            Some(seen) => output.with_seen(seen),
                            None => output,
                        }
                    }
                    Err(message) => ToolOutput::error(message),
                },
            }
        })
    }
}

/// Streams a file line by line from the reader's buffer, keeping at most
/// `LINE_CAP` bytes of a line even when the line is huge.
struct Lines<'a> {
    reader: &'a mut dyn BufRead,
    consumed: u64,
    /// The bytes the file holds, when the probe holds all of them.
    end: Option<u64>,
    /// The line being read, emptied and refilled for every line so that a read
    /// costs no allocation per line.
    line: Line,
    /// Whether a line pushed so far was cut at the line cap.
    cut: bool,
}

impl Lines<'_> {
    fn new(reader: &mut dyn BufRead, end: Option<u64>) -> Lines<'_> {
        Lines {
            reader,
            consumed: 0,
            end,
            line: Line::default(),
            cut: false,
        }
    }

    /// Whether every byte `end` names is read, so a read would find nothing.
    fn ended(&self) -> bool {
        self.end.is_some_and(|end| self.consumed >= end)
    }

    /// Reads the next line and appends it to `out` as `{number}\t{text}\n`.
    /// Returns false at the end of the stream.
    fn push_next(&mut self, out: &mut String, number: u64) -> io::Result<bool> {
        self.line.reset();
        if !self.scan(true)? {
            return Ok(false);
        }
        self.line.push_to(out, number);
        self.cut |= self.line.cut;
        Ok(true)
    }

    /// Skips the next line. Returns false at the end of the stream.
    fn skip(&mut self) -> io::Result<bool> {
        self.scan(false)
    }

    fn has_more(&mut self) -> io::Result<bool> {
        if self.ended() {
            return Ok(false);
        }
        Ok(!self.reader.fill_buf()?.is_empty())
    }

    /// Consumes one line, copying it into the line buffer when `keep`. Returns
    /// false when the stream had already ended.
    fn scan(&mut self, keep: bool) -> io::Result<bool> {
        if self.ended() {
            return Ok(false);
        }
        let mut any = false;
        loop {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                return Ok(any);
            }
            any = true;
            let newline = buf.iter().position(|&byte| byte == b'\n');
            let part = &buf[..newline.unwrap_or(buf.len())];
            if keep {
                self.line.adopt(part);
            }
            let used = newline.map_or(buf.len(), |at| at + 1);
            self.reader.consume(used);
            self.consumed += used as u64;
            if newline.is_some() {
                return Ok(true);
            }
        }
    }
}

/// One line, capped at `LINE_CAP` bytes.
#[derive(Default)]
struct Line {
    bytes: Vec<u8>,
    cut: bool,
}

impl Line {
    /// Empties the buffer for the next line, keeping its allocation.
    fn reset(&mut self) {
        self.bytes.clear();
        self.cut = false;
    }

    fn adopt(&mut self, part: &[u8]) {
        if self.cut {
            return;
        }
        let space = LINE_CAP - self.bytes.len();
        if part.len() > space {
            self.bytes.extend_from_slice(&part[..space]);
            self.cut = true;
        } else {
            self.bytes.extend_from_slice(part);
        }
    }

    /// Appends `{number}\t{text}\n`, without a CRLF file's `\r`.
    fn push_to(&self, out: &mut String, number: u64) {
        let bytes = match self.bytes.strip_suffix(b"\r") {
            Some(bytes) if !self.cut => bytes,
            _ => &self.bytes,
        };
        // The number goes into `out` directly, without a String of its own.
        let _ = write!(out, "{number}\t");
        out.push_str(&String::from_utf8_lossy(bytes));
        if self.cut {
            out.push_str("[line cut; more]");
        }
        out.push('\n');
    }
}

/// The starting capacity of the output: the file size bounded by the byte
/// cap, plus room for the line numbers and for one line over the cap so that a
/// normal read does not grow the buffer again.
fn out_capacity(size: u64) -> usize {
    size.min(BYTE_CAP as u64) as usize + LINE_CAP + 32
}

fn open_error(path: &Path, error: &io::Error) -> String {
    let reason = match error.kind() {
        io::ErrorKind::NotFound => "the file does not exist",
        io::ErrorKind::PermissionDenied => "permission denied",
        _ => "i/o error",
    };
    format!("cannot open {}: {reason}: {error}", path.display())
}

/// The name of this tool.
pub const NAME: &str = "read";

/// Builds the tool's spec.
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: concat!(
            "Read a text file. Each line is printed as `N<TAB>text`. ",
            "At most `limit` lines (default 2000) or 32 KB are shown; use `offset` to continue. ",
            "Lines over 2000 bytes are cut. ",
            "Image files (PNG, JPEG, GIF, WebP, BMP, TIFF) come back as images."
        )
        .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path of the file." },
                "offset": { "type": "integer", "minimum": 1, "description": "1-based line to start at; default 1." },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum lines to print; default 2000." }
            },
            "required": ["path"]
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    fn tool(tmp: &tempfile::TempDir) -> Read {
        Read::new(tmp.path())
    }

    /// A file that holds reagent's secrets is refused by read, edit, write and
    /// grep, by its own path and through a symlink, and grep's walk skips it.
    #[cfg(unix)]
    #[tokio::test]
    async fn file_tools_refuse_a_file_that_holds_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(tmp.path()).await.unwrap();
        let secret = root.join("auth.toml");
        tokio::fs::write(&secret, "[a]\nkey = \"sk-secret\"\n")
            .await
            .unwrap();
        tokio::fs::write(root.join("plain.txt"), "sk-secret\n")
            .await
            .unwrap();
        tokio::fs::symlink(&secret, root.join("link"))
            .await
            .unwrap();
        tokio::fs::hard_link(&secret, root.join("copy.toml"))
            .await
            .unwrap();
        reagent_config::guarded::guard(&secret);
        let cancel = CancellationToken::new();
        for path in ["auth.toml", "link"] {
            let calls: [(&dyn Tool, String); 4] = [
                (&Read::new(&root), format!(r#"{{"path":"{path}"}}"#)),
                (
                    &crate::edit::Edit::new(&root),
                    format!(r#"{{"path":"{path}","old_string":"sk-secret","new_string":"x"}}"#),
                ),
                (
                    &crate::write::Write::new(&root),
                    format!(r#"{{"path":"{path}","content":"x"}}"#),
                ),
                (
                    &crate::grep::Grep::new(&root),
                    format!(r#"{{"pattern":"sk-secret","path":"{path}"}}"#),
                ),
            ];
            for (tool, args) in calls {
                let output = tool.run(&args, &cancel).await;
                assert!(output.is_error, "{args}: {}", output.content);
                assert!(
                    output.content.contains("secrets"),
                    "{args}: {}",
                    output.content
                );
                assert!(
                    !output.content.contains("sk-secret\""),
                    "{args}: {}",
                    output.content
                );
            }
        }
        let walked = crate::grep::Grep::new(&root)
            .run(r#"{"pattern":"sk-secret"}"#, &cancel)
            .await;
        assert!(walked.content.contains("plain.txt"), "{}", walked.content);
        assert!(!walked.content.contains("auth.toml"), "{}", walked.content);
        assert!(!walked.content.contains("copy.toml"), "{}", walked.content);
        let kept = tokio::fs::read_to_string(&secret).await.unwrap();
        assert!(kept.contains("sk-secret"), "the secret file is unchanged");
    }

    async fn write(tmp: &tempfile::TempDir, name: &str, contents: &str) -> PathBuf {
        let path = tmp.path().join(name);
        tokio::fs::write(&path, contents).await.unwrap();
        path
    }

    #[tokio::test]
    async fn read_byte_cap_stops_and_names_the_next_offset() {
        let tmp = tempfile::tempdir().unwrap();
        let line = "x".repeat(99);
        let text = format!("{line}\n").repeat(1000);
        write(&tmp, "big.txt", &text).await;
        let output = tool(&tmp)
            .run(r#"{"path":"big.txt"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        let content = output.content.as_ref();
        assert!(content.len() <= BYTE_CAP + 200, "{} bytes", content.len());
        let last = content.lines().last().unwrap_or_default();
        assert!(last.contains("more bytes; use offset="), "{last}");
        let next: usize = last
            .rsplit("offset=")
            .next()
            .and_then(|rest| rest.trim_end_matches(']').parse().ok())
            .expect("an offset");
        let shown = content.lines().count() - 1;
        assert_eq!(next, shown + 1);
    }

    #[tokio::test]
    async fn read_byte_cap_leaves_a_small_file_whole() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert_eq!(output.content.as_ref(), "1\ta\n2\tb\n");
    }

    #[tokio::test]
    async fn reads_from_the_start_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(output.content.as_ref(), "1\ta\n2\tb\n3\tc\n");
    }

    #[tokio::test]
    async fn offset_skips_lines_and_numbers_from_there() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\nd\ne\n").await;
        let output = tool(&tmp)
            .run(
                r#"{"path":"f.txt","offset":3,"limit":2}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(
            output.content.as_ref(),
            "3\tc\n4\td\n[2 more bytes; use offset=5]\n"
        );
    }

    #[tokio::test]
    async fn offset_past_the_end_reports_nothing_after() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt","offset":10}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert!(
            output
                .content
                .ends_with("f.txt has 3 line(s); offset=10 is past the end"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn offset_just_past_the_end_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt","offset":4}"#, &CancellationToken::new())
            .await;
        assert!(
            output
                .content
                .ends_with("has 3 line(s); offset=4 is past the end"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn an_empty_file_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert!(
            output.content.ends_with("f.txt is empty"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn a_crlf_file_is_printed_without_cr() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\r\nb\r\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert_eq!(output.content.as_ref(), "1\ta\n2\tb\n");
    }

    #[tokio::test]
    async fn a_last_line_without_a_newline_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert_eq!(output.content.as_ref(), "1\ta\n2\tb\n");
    }

    #[tokio::test]
    async fn the_limit_stops_the_read_on_a_huge_file() {
        use tokio::io::AsyncWriteExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.txt");
        let mut file = tokio::fs::File::create(&path).await.unwrap();
        file.write_all(b"first\n").await.unwrap();
        file.write_all(&b"xx\n".repeat(5000)).await.unwrap();
        file.set_len(1 << 40).await.unwrap();
        drop(file);
        let output = tool(&tmp)
            .run(r#"{"path":"big.txt","limit":1}"#, &CancellationToken::new())
            .await;
        let rest = (1_u64 << 40) - 6;
        assert_eq!(
            output.content.as_ref(),
            format!("1\tfirst\n[{rest} more bytes; use offset=2]\n")
        );
    }

    #[tokio::test]
    async fn cancel_stops_a_read() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\n").await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let output = tool(&tmp).run(r#"{"path":"f.txt"}"#, &cancel).await;
        assert!(output.is_error);
        assert_eq!(output.content.as_ref(), "cancelled");
    }

    #[tokio::test]
    async fn limit_stops_and_reports_more_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let mut contents = String::new();
        for i in 1..=10 {
            contents.push_str(&format!("line {i}\n"));
        }
        write(&tmp, "f.txt", &contents).await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt","limit":3}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        let text = output.content.as_ref();
        assert_eq!(
            text,
            "1\tline 1\n2\tline 2\n3\tline 3\n[50 more bytes; use offset=4]\n"
        );
    }

    #[tokio::test]
    async fn missing_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"nope.txt"}"#, &CancellationToken::new())
            .await;
        assert!(output.is_error);
        assert!(output.content.contains("cannot open"), "{}", output.content);
    }

    #[tokio::test]
    async fn bad_args_are_an_error_not_a_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tool(&tmp).run("not json", &CancellationToken::new()).await;
        assert!(output.is_error);
        assert!(output.content.starts_with("invalid arguments"));
    }

    #[tokio::test]
    async fn long_lines_are_cut_with_a_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let long = "x".repeat(LINE_CAP + 50);
        write(&tmp, "f.txt", &format!("{long}\nz\n")).await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt","limit":1}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        let text = output.content.as_ref();
        assert!(text.starts_with("1\t"));
        let body = &text["1\t".len()..];
        assert!(
            body.starts_with(&"x".repeat(LINE_CAP)),
            "line body not capped"
        );
        assert!(text.contains("[line cut; more]"), "{}", text);
    }

    /// The 64x48 PNG the image tests use, copied into this crate's fixtures so
    /// a read is checked against the bytes on disk.
    const SHOT: &[u8] = include_bytes!("../tests/fixtures/shot.png");

    /// A 4000x3000 JPEG, encoded the way the image crate's tests make one.
    fn big_jpeg() -> Vec<u8> {
        let data: Vec<u8> = (0..3000u32)
            .flat_map(|y| (0..4000u32).flat_map(move |x| [(x / 16) as u8, (y / 16) as u8, 90]))
            .collect();
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 80)
            .encode(&data, 4000, 3000, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    /// The bytes the base64 text of `image` decodes to.
    fn decoded(image: &reagent_ai::Image) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(image.data.as_bytes())
            .expect("the image data is base64")
    }

    #[tokio::test]
    async fn an_image_comes_back_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp.path().join("shot.png"), SHOT)
            .await
            .unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"shot.png"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(output.content.as_ref(), "[image 64x48]");
        assert_eq!(output.images().len(), 1);
        let image = &output.images()[0];
        assert_eq!(image.media_type, reagent_ai::ImageType::Png);
        assert_eq!((image.width, image.height), (64, 48));
        assert_eq!(decoded(image), SHOT);
        // An image has no lines, so there is no re-read note either.
        assert!(output.seen.is_none());
        assert!(output.object.is_some());
    }

    #[tokio::test]
    async fn a_large_image_comes_back_shrunk_with_its_note() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp.path().join("big.jpg"), big_jpeg())
            .await
            .unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"big.jpg"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(
            output.content.as_ref(),
            "[image 4000x3000 -> 2000x1500]",
            "the crate's note names the change"
        );
        assert_eq!(output.images().len(), 1);
        let image = &output.images()[0];
        assert_eq!(image.media_type, reagent_ai::ImageType::Jpeg);
        assert_eq!((image.width, image.height), (2000, 1500));
    }

    #[tokio::test]
    async fn an_image_over_the_cap_is_refused_before_it_is_read() {
        use tokio::io::AsyncWriteExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("huge.png");
        // A sparse file: the PNG magic, then a length past the cap. A read of
        // it would hold 64 MiB, so the size alone must refuse it.
        {
            let mut file = tokio::fs::File::create(&path).await.unwrap();
            file.write_all(&SHOT[..8]).await.unwrap();
            file.set_len(IMAGE_CAP + 1).await.unwrap();
        }
        let output = tool(&tmp)
            .run(r#"{"path":"huge.png"}"#, &CancellationToken::new())
            .await;
        assert!(output.is_error, "{}", output.content);
        let content = output.content.as_ref();
        assert!(content.contains("67108865"), "{content}");
        assert!(content.contains("64 MiB"), "{content}");
        assert!(output.images().is_empty());
    }

    #[tokio::test]
    async fn random_bytes_keep_the_binary_error() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes: Vec<u8> = (0..4096).map(|i| (i * 37 % 256) as u8).collect();
        tokio::fs::write(tmp.path().join("noise.dat"), &bytes)
            .await
            .unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"noise.dat"}"#, &CancellationToken::new())
            .await;
        assert!(output.is_error);
        assert!(output.content.contains("binary"), "{}", output.content);
        assert!(output.images().is_empty());
    }

    #[tokio::test]
    async fn a_text_file_that_starts_with_bm_reads_as_text() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(
            tmp.path().join("bmw.txt"),
            "BMW service notes\noil change due\n",
        )
        .await
        .unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"bmw.txt"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert!(
            output.content.contains("oil change due"),
            "{}",
            output.content
        );
        assert!(output.images().is_empty());
    }

    /// One image read is still one job: the open, the read and `prepare`.
    #[tokio::test]
    async fn one_hop_reads_an_image() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp.path().join("shot.png"), SHOT)
            .await
            .unwrap();
        crate::blocking::reset_hops();
        let output = tool(&tmp)
            .run(r#"{"path":"shot.png"}"#, &CancellationToken::new())
            .await;
        assert_eq!(output.content.as_ref(), "[image 64x48]");
        assert_eq!(crate::blocking::hops(), 1);
    }

    #[tokio::test]
    async fn binary_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = [0u8, 1, 2, 3, 4];
        tokio::fs::write(tmp.path().join("bin.dat"), bytes)
            .await
            .unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"bin.dat"}"#, &CancellationToken::new())
            .await;
        assert!(output.is_error);
        assert!(output.content.contains("binary"), "{}", output.content);
    }

    #[tokio::test]
    async fn reads_a_100_mb_sparse_file_near_the_end() {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.txt");
        {
            let mut file = tokio::fs::File::create(&path).await.unwrap();
            // 2000 short text lines so the binary probe (first 8 KiB) sees
            // no NUL and the line count is meaningful.
            for i in 0..2000 {
                file.write_all(format!("line {i}\n").as_bytes())
                    .await
                    .unwrap();
            }
            // Sparse hole of 100 MB of NULs; it forms one huge line that the
            // reader must stream, not hold in memory.
            file.set_len(100 * 1024 * 1024).await.unwrap();
            file.seek(std::io::SeekFrom::Start(100 * 1024 * 1024 - 1))
                .await
                .unwrap();
            file.write_all(b"\nlast line\n").await.unwrap();
        }
        let start = std::time::Instant::now();
        let output = tool(&tmp)
            .run(
                r#"{"path":"big.txt","offset":2002,"limit":1}"#,
                &CancellationToken::new(),
            )
            .await;
        let elapsed = start.elapsed();
        assert!(!output.is_error, "{}", output.content);
        // About 2 s warm; a cold cache or a busy machine can take 7-18 s. A
        // reader that loads or rescans the file is far slower than 30 s.
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "took too long: {elapsed:?}"
        );
        assert_eq!(
            output.content.as_ref(),
            "2002\tlast line\n",
            "expected the last line near the end of the sparse file"
        );
    }

    /// A file that counts the reads which reach it.
    struct Counted {
        bytes: Vec<u8>,
        at: usize,
        reads: Rc<Cell<usize>>,
    }

    impl io::Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads.set(self.reads.get() + 1);
            let take = (self.bytes.len() - self.at).min(buf.len());
            let end = self.at + take;
            buf[..take].copy_from_slice(&self.bytes[self.at..end]);
            self.at = end;
            Ok(take)
        }
    }

    /// Skipping lines must read the file in `READ_BUF` pieces: the 8 KB
    /// default would cost eight times as many read hops on a network file
    /// system. The reads that reach the file are counted, not the lines.
    #[test]
    fn skipping_lines_reads_the_file_in_large_buffers() {
        let line = format!("{}\n", "x".repeat(99));
        let text = line.repeat(1000);
        let size = text.len();
        let reads = Rc::new(Cell::new(0));
        let file = Counted {
            bytes: text.into_bytes(),
            at: 0,
            reads: Rc::clone(&reads),
        };
        let mut reader = BufReader::with_capacity(READ_BUF, (&b""[..]).chain(file));
        let mut feed = Lines::new(&mut reader, None);
        let mut lines = 0;
        while feed.skip().unwrap() {
            lines += 1;
        }
        assert_eq!(lines, 1000);
        let most = size / READ_BUF + 2;
        eprintln!("reads: {} for {size} bytes, at most {most}", reads.get());
        assert!(
            reads.get() <= most,
            "{} reads for {size} bytes, over {most}",
            reads.get()
        );
    }

    #[tokio::test]
    async fn reread_a_plain_read_records_the_range_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(&tmp, "f.txt", "a\nb\nc\n").await;
        let metadata = tokio::fs::metadata(&path).await.unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        let seen = output.seen.expect("a read reports the lines it showed");
        assert_eq!(seen.path.as_ref(), "f.txt");
        assert_eq!(seen.key, Identity::new(&metadata, &path).await);
        assert_eq!((seen.start, seen.end), (1, 3));
    }

    #[tokio::test]
    async fn reread_a_limit_records_the_last_line_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let mut contents = String::new();
        for i in 1..=10 {
            contents.push_str(&format!("line {i}\n"));
        }
        write(&tmp, "f.txt", &contents).await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt","limit":3}"#, &CancellationToken::new())
            .await;
        let seen = output.seen.expect("a read reports the lines it showed");
        assert_eq!((seen.start, seen.end), (1, 3));
    }

    #[tokio::test]
    async fn reread_the_byte_cap_records_the_last_line_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let line = "x".repeat(99);
        let text = format!("{line}\n").repeat(1000);
        write(&tmp, "big.txt", &text).await;
        let output = tool(&tmp)
            .run(r#"{"path":"big.txt"}"#, &CancellationToken::new())
            .await;
        assert!(
            output.content.contains("more bytes; use offset="),
            "{}",
            output.content
        );
        let seen = output.seen.expect("a read reports the lines it showed");
        // Every line but the trailing `[N more bytes]` marker was shown.
        let shown = output.content.lines().count() - 1;
        assert_eq!((seen.start, seen.end), (1, shown as u64));
    }

    #[tokio::test]
    async fn reread_the_range_matches_the_file_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(&tmp, "f.txt", "a\nb\n").await;
        let metadata = tokio::fs::metadata(&path).await.unwrap();
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        let seen = output.seen.expect("a read reports the lines it showed");
        assert_eq!(seen.size, metadata.len());
        assert_eq!(seen.modified, metadata.modified().ok());
    }

    #[tokio::test]
    async fn reread_an_empty_range_records_no_seen() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\n").await;
        write(&tmp, "empty.txt", "").await;
        let past = tool(&tmp)
            .run(r#"{"path":"f.txt","offset":10}"#, &CancellationToken::new())
            .await;
        assert_eq!(past.seen, None, "a range past the end shows no lines");
        let empty = tool(&tmp)
            .run(r#"{"path":"empty.txt"}"#, &CancellationToken::new())
            .await;
        assert_eq!(empty.seen, None, "an empty file shows no lines");
    }

    /// The number a read object holds under `field`.
    fn field(object: &Object, field: &str) -> Option<u64> {
        object.fields.get(field).and_then(serde_json::Value::as_u64)
    }

    #[tokio::test]
    async fn read_object_has_start_end_and_next_offset() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\nd\ne\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt","limit":2}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(
            output.content.as_ref(),
            "1\ta\n2\tb\n[6 more bytes; use offset=3]\n"
        );
        let object = output.object.expect("a read gives a script an object");
        assert!(object.numbered, "the object's lines are numbered");
        assert_eq!(object.tail, None);
        assert_eq!(field(&object, "start"), Some(1));
        assert_eq!(field(&object, "end"), Some(2));
        assert_eq!(field(&object, "next_offset"), Some(3));
    }

    #[tokio::test]
    async fn read_object_whole_file_has_no_next_offset() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\n").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert_eq!(output.content.as_ref(), "1\ta\n2\tb\n3\tc\n");
        let object = output.object.expect("a read gives a script an object");
        assert_eq!(field(&object, "start"), Some(1));
        assert_eq!(field(&object, "end"), Some(3));
        assert_eq!(object.fields.get("next_offset"), None);
    }

    #[tokio::test]
    async fn read_object_empty_file() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "").await;
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert!(
            output.content.ends_with("f.txt is empty"),
            "{}",
            output.content
        );
        let object = output.object.expect("a read gives a script an object");
        assert!(object.numbered);
        assert_eq!(field(&object, "start"), Some(1));
        assert_eq!(field(&object, "end"), Some(0));
        assert_eq!(object.fields.get("next_offset"), None);
    }

    /// A three-line file: the open, the metadata and the probe are one job.
    #[tokio::test]
    async fn one_hop_read_small() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp, "f.txt", "a\nb\nc\n").await;
        crate::blocking::reset_hops();
        let output = tool(&tmp)
            .run(r#"{"path":"f.txt"}"#, &CancellationToken::new())
            .await;
        assert_eq!(output.content.as_ref(), "1\ta\n2\tb\n3\tc\n");
        assert_eq!(crate::blocking::hops(), 1);
    }

    /// A file over `READ_BUF`: the skip and the lines it prints are read in
    /// the same job that opened the file.
    #[tokio::test]
    async fn one_hop_read_large() {
        let tmp = tempfile::tempdir().unwrap();
        let line = format!("{}\n", "x".repeat(99));
        write(&tmp, "big.txt", &line.repeat(1000)).await;
        crate::blocking::reset_hops();
        let output = tool(&tmp)
            .run(
                r#"{"path":"big.txt","offset":500,"limit":3}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.starts_with("500\t"), "{}", output.content);
        assert_eq!(crate::blocking::hops(), 1);
    }

    /// A missing file fails in the one job, with the same error text.
    #[tokio::test]
    async fn one_hop_read_missing() {
        let tmp = tempfile::tempdir().unwrap();
        crate::blocking::reset_hops();
        let output = tool(&tmp)
            .run(r#"{"path":"nope.txt"}"#, &CancellationToken::new())
            .await;
        let missing = tmp.path().join("nope.txt");
        assert!(output.is_error);
        assert!(
            output.content.starts_with(&format!(
                "cannot open {}: the file does not exist",
                missing.display()
            )),
            "{}",
            output.content
        );
        assert_eq!(crate::blocking::hops(), 1);
    }

    #[test]
    fn read_effects_are_the_joined_path() {
        let read = Read::new("/work");
        assert_eq!(read.main_arg(), Some("path"));
        let effects = read.effects(r#"{"path":"a/b.txt"}"#);
        assert_eq!(effects.reads, vec![PathBuf::from("/work/a/b.txt")]);
        assert!(effects.writes.is_empty());
    }

    #[test]
    fn read_bad_args_have_no_effects() {
        let read = Read::new("/work");
        assert_eq!(read.effects("not json"), Effects::default());
        assert_eq!(read.effects(r#"{"path":""}"#), Effects::default());
    }
}
