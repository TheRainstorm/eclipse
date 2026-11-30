//! Editable, pinned introducers shared by the desktop, CLI and volunteer node.
//! Learned, expiring hints live in the discovery cache, outside this file.
use super::mesh::{self, Point};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const FILE: &str = "community.yaml";
const MAX_BYTES: usize = 128 * 1024;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    bootstrap: Vec<Seed>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Seed {
    Code(String),
    Point(Point),
}
#[derive(Serialize)]
struct Output<'a> {
    bootstrap: &'a [Point],
}

pub fn parse_yaml(text: &str) -> Result<Vec<Point>> {
    ensure!(
        text.len() <= MAX_BYTES,
        "community bootstrap YAML exceeds 128 KiB"
    );
    let document: Document = crate::config_file::from_yaml(text.as_bytes())
        .context("invalid community bootstrap YAML")?;
    let points = document
        .bootstrap
        .into_iter()
        .map(|seed| match seed {
            Seed::Code(code) => Point::parse(&code),
            Seed::Point(point) => Ok(point),
        })
        .collect::<Result<Vec<_>>>()?;
    mesh::validate_points(&points)?;
    Ok(points)
}
pub fn to_yaml(points: &[Point]) -> Result<Vec<u8>> {
    mesh::validate_points(points)?;
    crate::config_file::encode(&Output { bootstrap: points })
}
fn file(path: &Path) -> Result<Option<Vec<u8>>> {
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        m.is_file() && !m.is_symlink(),
        "bootstrap path must be a regular file: {}",
        path.display()
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            m.file_attributes() & 0x400 == 0,
            "bootstrap path cannot be a reparse point"
        );
    }
    crate::config_file::bytes(path, MAX_BYTES, false)
}
fn parse(data: &[u8], path: &Path) -> Result<Vec<Point>> {
    parse_yaml(std::str::from_utf8(data)?)
        .with_context(|| format!("community bootstrap: {}", path.display()))
}
pub(crate) fn load_existing(path: &Path) -> Result<Option<Vec<Point>>> {
    file(path)?.map(|data| parse(&data, path)).transpose()
}
pub fn load_file(path: &Path) -> Result<Vec<Point>> {
    load_existing(path)?
        .with_context(|| format!("missing community bootstrap file: {}", path.display()))
}
pub fn load(config: &crate::Config) -> Result<Vec<Point>> {
    load_directory(&config.data_dir)
}
pub fn load_directory(directory: &Path) -> Result<Vec<Point>> {
    let path = directory.join(FILE);
    if let Some(points) = load_existing(&path)? {
        return Ok(points);
    }
    let executable = std::env::current_exe()?;
    let template = executable
        .parent()
        .context("application directory unavailable")?
        .join(FILE);
    let bytes = file(&template)?
        .unwrap_or_else(|| include_bytes!("../../../../../assets/community.yaml").to_vec());
    let parsed = parse(&bytes, &template)?;
    if crate::config_file::create_if_absent(&path, &bytes)? {
        Ok(parsed)
    } else {
        load_file(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_node_codes_and_readable_pins_and_preserves_explicit_empty() {
        let root = tempfile::tempdir().unwrap();
        let code = mesh::code(root.path(), "127.0.0.1:9001".parse().unwrap()).unwrap();
        let point = Point::parse(&code).unwrap();
        assert_eq!(
            parse_yaml(&format!("bootstrap:\n  - '{code}'")).unwrap(),
            vec![point.clone()]
        );
        let document = to_yaml(std::slice::from_ref(&point)).unwrap();
        assert_eq!(
            parse_yaml(std::str::from_utf8(&document).unwrap()).unwrap(),
            vec![point]
        );
        assert!(parse_yaml("bootstrap: [unknown-identity]").is_err());
        let file = root.path().join(FILE);
        std::fs::write(&file, "bootstrap: []\n").unwrap();
        assert!(load_directory(root.path()).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "bootstrap: []\n");
        std::fs::write(&file, "bootstrap: [\n").unwrap();
        assert!(load_directory(root.path()).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "bootstrap: [\n");
    }
}
