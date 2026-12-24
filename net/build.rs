// Gzips everything under web/ at build time and writes a sorted lookup table.
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use flate2::{Compression, write::GzEncoder};

// A file type missing here fails the build, so it cannot be served with the wrong type.
fn mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => return None,
    })
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read web dir") {
        let path = entry.expect("read web entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let web = manifest
        .join("../web")
        .canonicalize()
        .expect("web/ not found");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", web.display());

    let mut files = Vec::new();
    walk(&web, &mut files);
    let mut entries: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(&web).unwrap();
            let parts: Vec<_> = rel
                .iter()
                .map(|s| s.to_str().expect("utf-8 name"))
                .collect();
            (format!("/{}", parts.join("/")), p)
        })
        .collect();
    entries.sort();

    let mut table = String::from("static ASSETS: &[(&str, &str, &[u8])] = &[\n");
    for (i, (url, path)) in entries.iter().enumerate() {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let mime = mime(ext)
            .unwrap_or_else(|| panic!("no MIME type for {url}: add its extension to net/build.rs"));
        let data = std::fs::read(path).expect("read asset");
        let mut enc = GzEncoder::new(Vec::new(), Compression::new(9));
        enc.write_all(&data).unwrap();
        let gz = enc.finish().unwrap();
        let gz_path = out_dir.join(format!("asset{i}.gz"));
        std::fs::write(&gz_path, gz).unwrap();
        writeln!(
            table,
            "    ({url:?}, {mime:?}, include_bytes!({:?})),",
            gz_path.display().to_string()
        )
        .unwrap();
    }
    table.push_str("];\n");
    std::fs::write(out_dir.join("assets.rs"), table).unwrap();
}
