use crate::config::MAX_MCP_MESSAGE_BYTES;
use std::io::{self, BufRead};

pub fn read_next_message<R: BufRead>(reader: &mut R) -> io::Result<Option<String>> {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_start_matches('\u{FEFF}').trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((hdr_name, hdr_val)) = parse_header_line(trimmed) {
            let mut content_len: Option<usize> = None;
            if hdr_name.eq_ignore_ascii_case("content-length") {
                content_len = Some(parse_content_length(hdr_val, trimmed)?);
            }

            loop {
                let mut hdr = String::new();
                let hn = reader.read_line(&mut hdr)?;
                if hn == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "EOF inside message headers",
                    ));
                }
                let hdr_trimmed = hdr.trim();
                if hdr_trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = parse_header_line(hdr_trimmed) {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_len = Some(parse_content_length(val, hdr_trimmed)?);
                    }
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Malformed header line: {hdr_trimmed}"),
                    ));
                }
            }

            let content_len = content_len.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Missing Content-Length header in framed message",
                )
            })?;
            let mut buf = vec![0u8; content_len];
            reader.read_exact(&mut buf)?;
            let body = String::from_utf8(buf).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid UTF-8 body: {e}"),
                )
            })?;
            let clean_body = body.trim_start_matches('\u{FEFF}').to_string();
            return Ok(Some(clean_body));
        }
        return Ok(Some(trimmed.to_string()));
    }
}

pub fn parse_content_length(raw_val: &str, full_line: &str) -> io::Result<usize> {
    let len: usize = raw_val.trim().parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid Content-Length header: {full_line}"),
        )
    })?;
    if len > MAX_MCP_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Content-Length {len} exceeds maximum allowed frame size ({MAX_MCP_MESSAGE_BYTES} bytes)"
            ),
        ));
    }
    Ok(len)
}

pub fn parse_header_line(line: &str) -> Option<(&str, &str)> {
    let (name, val) = line.split_once(':')?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some((name, val))
}
