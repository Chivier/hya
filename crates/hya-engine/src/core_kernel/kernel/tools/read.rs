//! Standard `read` tool for `hya-core`.

use super::{
    MAX_CODING_OUTPUT_BYTES as MAX_OUT, args, assert_external_directory, cap, check_cancel, ensure,
    map_handle_error, relative_title, resolve,
};
use crate::core_kernel::output_cap::{
    MAX_METADATA_ITEMS, json_char_len, serialized_string_len, serialized_string_len_within,
};
use crate::tool::handle::{
    ArtifactId, HandleError, HandleRef, HandleRouter, HandleScheme, Projection,
};
use crate::tool::path::{display_path, open_regular_file};
use crate::tool::{Action, MAX_CODING_ATTACHMENT_BYTES as MAX_ATT, Resource, ToolCtx, ToolError};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
use memchr::memchr_iter;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BinaryHeap;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Read as _};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};

const MAX_DECODED: usize = 512 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub(super) async fn exec(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    if let Some(o) = input.as_object() {
        for f in ["offset", "limit"] {
            ensure!(
                !o.get(f).is_some_and(Value::is_null),
                "{f} must not be null"
            );
        }
    }
    let Args {
        path,
        offset,
        limit,
    } = args(input)?;
    ensure!(!path.is_empty(), "read requires a non-empty `path` string");
    ensure!(
        offset != Some(0),
        "offset must be a positive 1-based integer"
    );
    ensure!(limit != Some(0), "limit must be a positive integer");
    let handles = ctx.handles();
    if path.starts_with("local://") || path.starts_with("artifact://") {
        let handle: HandleRef = path.parse().map_err(map_handle_error)?;
        if let Projection::Search { query } = handle.projection() {
            let recent = handle.path() == "recent";
            let sources = if recent {
                crate::core_kernel::output_cap::RECENT_ARTIFACTS
                    .try_with(Clone::clone)
                    .unwrap_or_default()
            } else {
                handle
                    .path()
                    .split(',')
                    .map(ArtifactId::parse)
                    .take(5)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(map_handle_error)?
            };
            ensure!(!sources.is_empty(), "no recent ranked results available");
            ensure!(
                sources.len() <= 4,
                "search accepts at most four artifact IDs"
            );
            // Check each resource before opening any of them. Never enumerate
            // unrelated files in the shared worktree, including other sessions.
            for id in &sources {
                ctx.permission
                    .assert(Action::Read, Resource::Path(format!("artifact://{id}")))
                    .await?;
            }
            check_cancel(ctx)?;
            let cancel = ctx.cancel.clone();
            let query = query.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut text = String::new();
                for id in &sources {
                    if cancel.is_cancelled() {
                        return Err(ToolError::Cancelled);
                    }
                    if recent || sources.len() > 1 {
                        text.push_str(&format!("artifact://{id}\n"));
                    }
                    let body = match handles.artifacts().resolve(id) {
                        Err(HandleError::NotFound(_)) if recent => {
                            text.push_str("[artifact unavailable]\n");
                            continue;
                        }
                        other => other.map_err(map_handle_error)?,
                    };
                    let hits = crate::tool::preview::search_with_budget(
                        &body,
                        &query,
                        2000 / sources.len(),
                    );
                    text.push_str(if hits.is_empty() {
                        "[no matching rows]\n"
                    } else {
                        &hits
                    });
                }
                let total = text.lines().count();
                let start = text
                    .split_inclusive('\n')
                    .take(offset.unwrap_or(1) - 1)
                    .map(str::len)
                    .sum::<usize>();
                format_text(&path, &path, &text[start..], total, offset, limit)
            })
            .await
            .map_err(io::Error::other)?;
            check_cancel(ctx)?;
            return result;
        }
        if handle.projection() == &Projection::Whole {
            ctx.permission
                .assert(Action::Read, Resource::Path(path.clone()))
                .await?;
            check_cancel(ctx)?;
            let cancel = ctx.cancel.clone();
            let result = tokio::task::spawn_blocking(move || {
                read_file_handle(&handles, &handle, &path, offset, limit, &cancel)
            })
            .await
            .map_err(io::Error::other)?;
            check_cancel(ctx)?;
            return result;
        }
    }
    match handles.resolve_uri(ctx.session, &path).await {
        Ok(r) => {
            check_cancel(ctx)?;
            ctx.permission
                .assert(Action::Read, Resource::Path(path.clone()))
                .await?;
            check_cancel(ctx)?;
            let b = r.body.as_bytes();
            let total =
                memchr_iter(b'\n', b).count() + usize::from(!b.is_empty() && !b.ends_with(b"\n"));
            let s = offset.filter(|&o| o > 1).map_or(0, |o| {
                memchr_iter(b'\n', b).nth(o - 2).map_or(b.len(), |i| i + 1)
            });
            return format_text(&path, &path, &r.body[s..], total, offset, limit);
        }
        Err(HandleError::NotAHandle(_)) => {}
        Err(e) => return Err(map_handle_error(e)),
    }
    let resolved = resolve(&ctx.workdir, &path);
    assert_external_directory(ctx, &resolved, false).await?;
    check_cancel(ctx)?;
    ctx.permission
        .assert(Action::Read, Resource::Path(display_path(&resolved)))
        .await?;
    check_cancel(ctx)?;
    let (title, cancel) = (relative_title(&resolved, &ctx.workdir), ctx.cancel.clone());
    let res =
        tokio::task::spawn_blocking(move || read_path(&resolved, &title, offset, limit, &cancel))
            .await
            .map_err(io::Error::other)?;
    check_cancel(ctx)?;
    res
}

fn read_file_handle(
    handles: &HandleRouter,
    handle: &HandleRef,
    uri: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let file = match handle.scheme() {
        HandleScheme::Local => {
            let target = handles
                .local_read_target(handle)
                .map_err(map_handle_error)?;
            open_read_file(&target, uri, &fs::metadata(&target)?)?
        }
        HandleScheme::Artifact => {
            let id = ArtifactId::parse(handle.path()).map_err(map_handle_error)?;
            handles
                .artifacts()
                .open_body(&id)
                .map_err(map_handle_error)?
        }
        HandleScheme::Skill => unreachable!("skill handles do not use paged file reads"),
    };
    read_text(file, uri, uri, offset, limit, cancel)
}

fn decode_image(mime: &str, bytes: &[u8]) -> Result<(), String> {
    let chk = |sz: Option<usize>| {
        sz.filter(|&n| n <= MAX_DECODED)
            .ok_or_else(|| format!("decoded image is larger than {MAX_DECODED} bytes"))
    };
    let se = |e: &dyn std::fmt::Display| e.to_string();
    match mime {
        "image/png" => {
            let mut d = png::Decoder::new_with_limits(
                Cursor::new(bytes),
                png::Limits { bytes: MAX_DECODED },
            );
            d.set_transformations(png::Transformations::EXPAND);
            let mut r = d.read_info().map_err(|e| se(&e))?;
            // Validate the complete first frame, including every Adam7 pass.
            // Attachments use the original bytes, so no pixel canvas is needed.
            chk(r.output_buffer_size())?;
            while r.next_interlaced_row().map_err(|e| se(&e))?.is_some() {}
        }
        "image/jpeg" => {
            let opts = DecoderOptions::default()
                .set_strict_mode(false)
                .set_max_width(usize::MAX)
                .set_max_height(usize::MAX);
            let mut d = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), opts);
            d.decode_headers().map_err(|e| se(&e))?;
            if let Some(
                sp @ (ColorSpace::RGB | ColorSpace::RGBA | ColorSpace::Luma | ColorSpace::LumaA),
            ) = d.input_colorspace()
            {
                d.set_options(opts.jpeg_set_out_colorspace(sp));
            }
            d.decode_into(&mut vec![0; chk(d.output_buffer_size())?])
                .map_err(|e| se(&e))?;
        }
        "image/gif" => {
            let mut opts = gif::DecodeOptions::new();
            opts.set_color_output(gif::ColorOutput::RGBA);
            let mut d = opts.read_info(bytes).map_err(|e| se(&e))?;
            chk(Some(usize::from(d.width()) * usize::from(d.height()) * 4))?;
            if d.read_next_frame().map_err(|e| se(&e))?.is_none() {
                return Err("no image frame".into());
            }
        }
        "image/webp" => {
            let mut d = image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| se(&e))?;
            d.read_image(&mut vec![0; chk(d.output_buffer_size())?])
                .map_err(|e| se(&e))?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn read_path(
    path: &Path,
    title: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let meta = fs::metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            ToolError::from(
                ToolFailure::new(
                    FailureKind::Io,
                    "FILE_NOT_FOUND",
                    format!("File or directory `{title}` does not exist."),
                )
                .hint("Check the path or list the parent directory.")
                .retryable(false),
            )
        } else {
            e.into()
        }
    })?;
    if meta.is_dir() {
        return read_dir(path, title, offset, limit, cancel);
    }
    let file = open_read_file(path, title, &meta)?;
    let mut rdr = BufReader::with_capacity(64 * 1024, file);
    let b = rdr.fill_buf()?;
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let s = &b[..b.len().min(8 * 1024)];
    let mime = if s.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if s.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if s.starts_with(b"GIF87a") || s.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if s.starts_with(b"RIFF") && s.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    };
    if let Some(mime) = mime {
        let mut attachment =
            json!([{"type": "file", "mime": mime, "url": format!("data:{mime};base64,")}]);
        let max = MAX_ATT.saturating_sub(attachment.to_string().len()) / 4 * 3;
        let (mut size, mut bytes) = (meta.len(), Vec::new());
        if size <= max as u64 {
            bytes.reserve_exact(size as usize);
            rdr.take(max as u64 + 1).read_to_end(&mut bytes)?;
            size = bytes.len() as u64;
        }
        let disp = display_path(path);
        return cap(if size > max as u64 {
            json!({"title": title, "output": format!("Image file ({mime}, {size} bytes). It is larger than the limit of {max} bytes for an image in a tool result, so it is not attached. Downscale or crop it with a program and read the smaller file."), "metadata": {"path": disp, "truncated": false}})
        } else if let Err(err) = decode_image(mime, &bytes) {
            json!({"title": title, "output": format!("Image file ({mime}, {size} bytes). It does not decode as {mime} ({err}), so it is not attached. The file may be malformed or incomplete. Check the program that wrote it."), "metadata": {"path": disp, "truncated": false}})
        } else {
            // Encode into the final URL instead of retaining three copies of
            // the base64 payload (encode, format, and json!).
            if let Value::String(url) = &mut attachment[0]["url"] {
                STANDARD.encode_string(&bytes, url);
            }
            let mut result = json!({"title": title, "output": format!("Image file ({mime}, {size} bytes)."), "metadata": {"path": disp, "truncated": false}});
            result["attachments"] = attachment;
            result
        });
    }
    read_text(rdr, title, &display_path(path), offset, limit, cancel)
}

fn open_read_file(
    path: &Path,
    title: &str,
    metadata: &fs::Metadata,
) -> Result<fs::File, ToolError> {
    open_regular_file(path, metadata, true).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidInput {
            ToolError::Input(format!("{title} is not a regular file"))
        } else {
            e.into()
        }
    })
}

fn read_text(
    mut rdr: impl io::Read,
    title: &str,
    target: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let start = offset.unwrap_or(1) - 1;
    let end = start.saturating_add(limit.unwrap_or(usize::MAX));
    // Read in chunks, not lines: a newline-free file must not be buffered whole.
    // `buf[..carry]` holds a UTF-8 sequence split by the previous chunk.
    let (mut kept, mut total, mut open_line) = (String::new(), 0usize, false);
    let (mut buf, mut carry) = (vec![0u8; 64 * 1024], 0usize);
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    };
    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let n = carry + rdr.read(&mut buf[carry..])?;
        if n == carry {
            if carry > 0 {
                return Err(invalid().into());
            }
            break;
        }
        let text = match std::str::from_utf8(&buf[..n]) {
            Ok(t) => t,
            Err(e) if e.error_len().is_none() => {
                // SAFETY: from_utf8 validated `..valid_up_to()`.
                unsafe { std::str::from_utf8_unchecked(&buf[..e.valid_up_to()]) }
            }
            Err(_) => return Err(invalid().into()),
        };
        // Outside the requested page we still validate UTF-8 and count lines.
        let newlines = || memchr_iter(b'\n', text.as_bytes()).count();
        if total >= end || kept.len() >= MAX_OUT + 4 {
            total += newlines();
        } else if let Some(count) = (total < start)
            .then(newlines)
            .filter(|&n| n < start - total)
        {
            total += count;
        } else {
            for seg in text.split_inclusive('\n') {
                if total >= start && total < end && kept.len() < MAX_OUT + 4 {
                    let rem = (MAX_OUT + 4) - kept.len();
                    kept.push_str(&seg[..seg.floor_char_boundary(rem.min(seg.len()))]);
                }
                total += usize::from(seg.ends_with('\n'));
            }
        }
        if !text.is_empty() {
            open_line = !text.ends_with('\n');
        }
        let done = text.len();
        buf.copy_within(done..n, 0);
        carry = n - done;
    }
    total += usize::from(open_line);
    format_text(title, target, &kept, total, offset, limit)
}

fn read_dir(
    dir: &Path,
    title: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let (start, page) = (
        offset.unwrap_or(1),
        limit.unwrap_or(200).min(MAX_METADATA_ITEMS),
    );
    // Preserve the exact lexical page, including the slash appended to
    // directory names, without retaining the rest of a large directory.
    let needed = (start - 1).saturating_add(page);
    let mut first = BinaryHeap::new();
    let mut total = 0;
    for (i, entry) in fs::read_dir(dir)?.enumerate() {
        if i % 256 == 0 && cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let e = entry?;
        let mut name = e
            .file_name()
            .into_string()
            .unwrap_or_else(|n| n.to_string_lossy().into_owned());
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            name.push('/');
        }
        total += 1;
        if first.len() < needed {
            first.push(name);
        } else if let Some(mut last) = first.peek_mut()
            && name < *last
        {
            *last = name;
        }
    }
    if total > 0 && start > total {
        return Err(ToolFailure::new(
            FailureKind::Input,
            "OFFSET_OUT_OF_RANGE",
            format!("offset {start} is out of range for directory ({total} entries)"),
        )
        .hint(format!("Use an offset between 1 and {total}."))
        .retryable(false)
        .details(json!({"offset": start, "total_entries": total}))
        .into());
    }
    // Budget for the larger JSON array (quotes and commas instead of escaped
    // newlines) plus the longest continuation notice before advancing the cursor.
    let notice = format!(
        "\n\n[Showing entries {start}-{total} of {total}. Use offset={total} to continue.]"
    );
    let mut remaining = MAX_OUT.saturating_sub(serialized_string_len(&notice));
    let selected: Vec<String> = first
        .into_sorted_vec()
        .into_iter()
        .skip(start - 1)
        .take_while(|name| {
            let bytes = serialized_string_len(name) + 1;
            if bytes > remaining {
                return false;
            }
            remaining -= bytes;
            true
        })
        .collect();
    let end = if selected.is_empty() {
        0
    } else {
        start + selected.len() - 1
    };
    let (truncated, next) = (end < total, (end < total).then_some(end + 1));
    let mut output = selected.join("\n");
    if truncated {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&format!(
            "[Showing entries {start}-{end} of {total}. Use offset={} to continue.]",
            end + 1
        ));
    }
    cap(
        json!({"title": title, "output": output, "metadata": {"path": display_path(dir), "type": "directory", "entries": selected, "totalEntries": total, "offset": start, "truncated": truncated, "nextOffset": next}}),
    )
}

fn format_text(
    title: &str,
    target: &str,
    content: &str,
    total: usize,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Value, ToolError> {
    let start = offset.unwrap_or(1);
    if total > 0 && start > total {
        return Err(ToolFailure::new(
            FailureKind::Input,
            "OFFSET_OUT_OF_RANGE",
            format!("offset {start} is out of range for this file ({total} lines)"),
        )
        .hint(format!("Use an offset between 1 and {total}."))
        .retryable(false)
        .details(json!({"offset": start, "total_lines": total}))
        .into());
    }
    if total == 0
        || (offset.is_none() && limit.is_none() && serialized_string_len_within(content, MAX_OUT))
    {
        return cap(
            json!({"title": title, "output": if total == 0 { "" } else { content }, "metadata": {"path": target, "lineStart": usize::from(total > 0), "lineEnd": total, "totalLines": total, "truncated": false, "nextOffset": Value::Null}}),
        );
    }
    let worst = format!(
        "\n\n[Showing lines {start}-{total} of {total} ({MAX_OUT} byte limit). Use offset={} to continue.]",
        total.saturating_add(1)
    );
    let budget = MAX_OUT.saturating_sub(serialized_string_len(&worst));
    let (mut kept, mut used, mut byte_lim, mut output) = (0usize, 0usize, false, String::new());
    for line in content.split_terminator('\n').take(limit.unwrap_or(total)) {
        let (sep, lb) = (usize::from(kept > 0) * 2, serialized_string_len(line) - 2);
        if used.saturating_add(sep + lb) > budget {
            byte_lim = true;
            if kept == 0 {
                let (mut b, mut e) = (0, 0);
                for ch in line.chars() {
                    b += json_char_len(ch);
                    if b > budget {
                        break;
                    }
                    e += ch.len_utf8();
                }
                output.push_str(&line[..e]);
                kept = 1;
            }
            break;
        }
        if sep > 0 {
            output.push('\n');
        }
        output.push_str(line);
        (used, kept) = (used + sep + lb, kept + 1);
    }
    let end = start + kept - 1;
    let (truncated, next) = (byte_lim || end < total, (end < total).then_some(end + 1));
    if truncated {
        let why = if byte_lim {
            format!(" ({MAX_OUT} byte limit)")
        } else {
            String::new()
        };
        let cont = next.map_or_else(String::new, |n| format!(" Use offset={n} to continue."));
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&format!(
            "[Showing lines {start}-{end} of {total}{why}.{cont}]"
        ));
    }
    cap(
        json!({"title": title, "output": output, "metadata": {"path": target, "lineStart": start, "lineEnd": end, "totalLines": total, "truncated": truncated, "nextOffset": next}}),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_alloc::LIVE_PEAK;

    #[test]
    fn local_read_bounds_allocations_for_newline_free_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_file_handle_read_bounds_allocations(
            &dir,
            ".hya/local/large.txt",
            "local://large.txt",
        );
    }

    #[test]
    fn artifact_read_bounds_allocations_for_newline_free_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_file_handle_read_bounds_allocations(
            &dir,
            ".hya/tool-output/large",
            "artifact://large",
        );
    }

    fn assert_file_handle_read_bounds_allocations(dir: &tempfile::TempDir, file: &str, uri: &str) {
        let root = dir.path();
        let file = root.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::File::create(file).unwrap().set_len(32 << 20).unwrap();
        let handles = HandleRouter::new(root);
        let handle = uri.parse().unwrap();
        let cancel = CancellationToken::new();
        LIVE_PEAK.set(Some((0, 0)));
        let result = read_file_handle(&handles, &handle, uri, None, Some(1), &cancel);
        let (_, peak) = LIVE_PEAK.replace(None).unwrap();
        let result = result.unwrap();
        assert!(peak < 1 << 20, "paged read allocated {peak} bytes at peak");
        assert_eq!(result["metadata"]["totalLines"], 1);
        assert_eq!(result["metadata"]["truncated"], true);
    }

    #[test]
    fn png_validation_does_not_retain_decoded_frame() {
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 2048, 1024);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&vec![0; 8 << 20]).unwrap();
        }
        LIVE_PEAK.set(Some((0, 0)));
        let result = decode_image("image/png", &png);
        let (_, peak) = LIVE_PEAK.replace(None).unwrap();
        result.unwrap();
        assert!(peak < 2 << 20, "PNG validation allocated {peak} bytes");
        assert!(decode_image("image/png", &png[..png.len() / 2]).is_err());
    }

    #[test]
    fn directory_pages_resume_after_the_last_visible_entry() {
        check_directory_pages(&"a".repeat(200));
        #[cfg(unix)]
        check_directory_pages(&"\x01".repeat(200));
    }

    fn check_directory_pages(suffix: &str) {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<_> = (1..=301).map(|i| format!("{i:03}{suffix}")).collect();
        for name in &names {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let mut start = 1;
        loop {
            let page = read_dir(
                dir.path(),
                ".",
                Some(start),
                Some(300),
                &CancellationToken::new(),
            )
            .unwrap();
            let meta = &page["metadata"];
            let entries = meta["entries"].as_array().unwrap();
            assert!(!entries.is_empty());
            let end = start - 1 + entries.len();
            let expected = &names[start - 1..end];
            assert_eq!(meta["entries"], json!(expected));
            let output = page["output"].as_str().unwrap();
            assert_eq!(output.split("\n\n").next().unwrap(), expected.join("\n"));
            if end == names.len() {
                assert!(meta["nextOffset"].is_null());
                break;
            }
            assert_eq!(meta["nextOffset"], end + 1);
            start = end + 1;
        }
    }

    #[test]
    fn directory_page_includes_suffix_in_sort_order_and_counts_omitted_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["z", "a.txt", "b", "a0", ".hidden", "a!"] {
            fs::write(root.join(name), "").unwrap();
        }
        fs::create_dir(root.join("a")).unwrap();
        let page = |start, limit| {
            read_dir(
                root,
                ".",
                Some(start),
                Some(limit),
                &CancellationToken::new(),
            )
        };
        let out = page(3, 3).unwrap();
        assert_eq!(out["metadata"]["entries"], json!(["a.txt", "a/", "a0"]));
        assert_eq!(out["metadata"]["totalEntries"], 7);
        assert_eq!(out["metadata"]["nextOffset"], 6);
        assert_eq!(
            page(6, usize::MAX).unwrap()["metadata"]["entries"],
            json!(["b", "z"])
        );
        assert!(page(8, 1).is_err());
    }

    #[test]
    fn late_page_starts_inside_a_chunk_after_a_split_utf8_character() {
        let mut bytes = b"p\n".repeat(32_767);
        bytes.extend_from_slice("中\nselected\ntail".as_bytes());
        let out = read_text(
            &bytes[..],
            "x",
            "x",
            Some(32_769),
            Some(1),
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(out["metadata"]["lineStart"], 32_769);
        assert_eq!(out["metadata"]["totalLines"], 32_770);
        assert!(out["output"].as_str().unwrap().contains("selected"));
    }

    #[test]
    fn paged_read_counts_final_line_and_validates_skipped_bytes() {
        let mut bytes = b"x\n".repeat(100_000);
        bytes.extend_from_slice("尾".as_bytes());
        let read = |data: &[u8]| {
            read_text(
                data,
                "log",
                "log",
                Some(2),
                Some(1),
                &CancellationToken::new(),
            )
        };
        let out = read(&bytes).unwrap();
        assert_eq!(out["metadata"]["totalLines"], 100_001);
        assert_eq!(out["metadata"]["nextOffset"], 3);
        bytes.push(0xff);
        assert!(read(&bytes).is_err());
    }
}
