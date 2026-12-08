use std::fs::File;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rbx_dom_weak::{types::Ref, WeakDom};

/// Reads an `.rbxm`, `.rbxl`, `.rbxmx`, or `.rbxlx` file into a Roblox DOM.
pub fn read_model(path: &Path) -> Result<WeakDom> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    match extension(path).as_str() {
        "rbxm" | "rbxl" => {
            rbx_binary::from_reader(file).with_context(|| format!("decoding {}", path.display()))
        }
        "rbxmx" | "rbxlx" => rbx_xml::from_reader_default(file)
            .with_context(|| format!("decoding {}", path.display())),
        extension => bail!("unsupported Roblox model extension: .{extension}"),
    }
}

/// Writes the selected DOM instances as a binary or XML Roblox model/place file.
pub fn write_model(path: &Path, dom: &WeakDom, refs: &[Ref]) -> Result<()> {
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    match extension(path).as_str() {
        "rbxm" | "rbxl" => rbx_binary::to_writer(file, dom, refs)
            .with_context(|| format!("encoding {}", path.display())),
        "rbxmx" | "rbxlx" => rbx_xml::to_writer_default(file, dom, refs)
            .with_context(|| format!("encoding {}", path.display())),
        extension => bail!("unsupported Roblox model extension: .{extension}"),
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
