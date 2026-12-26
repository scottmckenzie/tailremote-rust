//! The web client, gzipped at build time (see build.rs).

#[derive(Debug, Clone, Copy)]
pub struct Asset {
    pub gzip: &'static [u8],
    pub mime: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

pub fn asset(path: &str) -> Option<Asset> {
    // The client is a single page; every display URL serves it.
    let key = if path == "/" || path.starts_with("/display/") {
        "/index.html"
    } else {
        path
    };
    let i = ASSETS.binary_search_by_key(&key, |a| a.0).ok()?;
    Some(Asset {
        gzip: ASSETS[i].2,
        mime: ASSETS[i].1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn unzip(a: Asset) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(a.gzip)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    fn web(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/../web/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn index_aliases() {
        let index = unzip(asset("/index.html").unwrap());
        assert_eq!(index, web("index.html"));
        assert_eq!(unzip(asset("/").unwrap()), index);
        assert_eq!(unzip(asset("/display/DISPLAY1").unwrap()), index);
        assert_eq!(unzip(asset("/display/").unwrap()), index);
        assert_eq!(
            asset("/index.html").unwrap().mime,
            "text/html; charset=utf-8"
        );
    }

    #[test]
    fn script_is_javascript_and_round_trips() {
        let a = asset("/app.js").unwrap();
        assert_eq!(a.mime.split(';').next().unwrap(), "text/javascript");
        assert_eq!(a.mime, "text/javascript; charset=utf-8");
        assert_eq!(unzip(a), web("app.js"));
    }

    #[test]
    fn nested_and_binary_files() {
        assert_eq!(unzip(asset("/i18n/de.json").unwrap()), web("i18n/de.json"));
        assert_eq!(asset("/i18n/de.json").unwrap().mime, "application/json");
        assert_eq!(unzip(asset("/icon-180.png").unwrap()), web("icon-180.png"));
        assert_eq!(asset("/icon-180.png").unwrap().mime, "image/png");
        assert_eq!(asset("/icon.svg").unwrap().mime, "image/svg+xml");
        assert_eq!(
            asset("/viewer.webmanifest").unwrap().mime,
            "application/manifest+json"
        );
        assert_eq!(asset("/style.css").unwrap().mime, "text/css; charset=utf-8");
    }

    #[test]
    fn unknown_and_traversal_give_none() {
        assert!(asset("/../Cargo.toml").is_none());
        assert!(asset("/nope").is_none());
        assert!(asset("").is_none());
        assert!(asset("/i18n").is_none());
        assert!(asset("/app.js/").is_none());
    }

    #[test]
    fn every_file_in_web_is_embedded() {
        fn walk(dir: &std::path::Path, base: &std::path::Path, n: &mut usize) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, base, n);
                } else {
                    // Joined by hand: Windows paths use `\`, URLs never do.
                    let url = p
                        .strip_prefix(base)
                        .unwrap()
                        .iter()
                        .fold(String::new(), |url, part| {
                            url + "/" + part.to_str().unwrap()
                        });
                    assert_eq!(
                        unzip(asset(&url).unwrap()),
                        std::fs::read(&p).unwrap(),
                        "{url}"
                    );
                    *n += 1;
                }
            }
        }
        let base = std::path::PathBuf::from(format!("{}/../web", env!("CARGO_MANIFEST_DIR")));
        let mut n = 0;
        walk(&base, &base, &mut n);
        assert_eq!(n, ASSETS.len());
    }
}
