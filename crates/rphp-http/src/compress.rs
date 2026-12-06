//! Response compression: gzip and brotli negotiation + application.

use flate2::write::GzEncoder;
use flate2::Compression as GzLevel;

/// Negotiated encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Gzip,
    Brotli,
}

/// Pick an encoding from the `Accept-Encoding` header. Prefers brotli.
/// `gzip`/`brotli` gate which encodings are available (config-driven).
pub fn negotiate(accept_encoding: Option<&str>, gzip: bool, brotli: bool) -> Option<Encoding> {
    let a = accept_encoding?;
    let mut best: Option<(u8, Encoding)> = None;
    for part in a.split(',') {
        let part = part.trim();
        let (name, q) = match part.split_once(';') {
            Some((n, rest)) => {
                let q = rest
                    .split(';')
                    .find_map(|p| {
                        let p = p.trim();
                        p.strip_prefix("q=").and_then(|v| v.parse::<f32>().ok())
                    })
                    .unwrap_or(1.0);
                (n.trim(), q)
            }
            None => (part, 1.0),
        };
        if q <= 0.0 {
            continue;
        }
        let enc = match name {
            "gzip" if gzip => Encoding::Gzip,
            "br" if brotli => Encoding::Brotli,
            _ => continue,
        };
        let qq = (q * 100.0) as u8;
        if best.as_ref().is_none_or(|(bq, _)| qq > *bq) {
            best = Some((qq, enc));
        }
    }
    best.map(|(_, e)| e)
}

/// Returns true when a content type is worth compressing.
pub fn is_compressible(mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    if m.starts_with("text/")
        || m.contains("json")
        || m.contains("javascript")
        || m.contains("xml")
        || m.contains("svg")
        || m.contains("wasm")
    {
        return true;
    }
    false
}

/// Compress `body` with `enc`.
pub fn compress(body: &[u8], enc: Encoding) -> Vec<u8> {
    match enc {
        Encoding::Gzip => {
            let mut e = GzEncoder::new(Vec::new(), GzLevel::fast());
            use std::io::Write;
            e.write_all(body).expect("gzip write");
            e.finish().expect("gzip finish")
        }
        Encoding::Brotli => {
            let mut out = Vec::with_capacity(body.len() / 3 + 64);
            let mut w = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
            use std::io::Write;
            w.write_all(body).expect("brotli write");
            drop(w);
            out
        }
    }
}
