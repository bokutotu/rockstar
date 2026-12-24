//! Compile the vendored VS Code icon theme into sorted, allocation-free lookup tables.
use serde_json::Value;
use std::{collections::BTreeMap, env, fmt::Write as _, fs, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new("vendor/material-icon-theme");
    println!("cargo::rerun-if-changed={}", root.display());
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);
    let dist = root.join("dist");
    let theme: Value = serde_json::from_slice(&fs::read(dist.join("material-icons.json"))?)?;
    let definitions = theme["iconDefinitions"].as_object().unwrap();

    // Keep the MIT notice in the binary alongside the original SVG bytes.
    let mut data = fs::read(root.join("LICENSE"))?;
    let mut ids = BTreeMap::new();
    let mut code = format!("static ICONS: [Icon; {}] = [\n", definitions.len());
    for (index, (name, definition)) in definitions.iter().enumerate() {
        ids.insert(name.as_str(), index);
        let path = definition["iconPath"].as_str().unwrap();
        let start = data.len();
        data.extend(fs::read(dist.join(path))?);
        writeln!(
            code,
            "Icon::new({:?}, {start}..{}),",
            label(name),
            data.len()
        )?;
    }
    code.push_str("];\n");

    for (constant, key) in [
        ("FILE", "file"),
        ("FOLDER", "folder"),
        ("OPEN_FOLDER", "folderExpanded"),
    ] {
        let index = ids[theme[key].as_str().unwrap()];
        writeln!(code, "const {constant}: usize = {index};")?;
    }
    for (table, key) in [
        ("FILE_NAMES", "fileNames"),
        ("EXTENSIONS", "fileExtensions"),
        ("LANGUAGES", "languageIds"),
        ("FOLDER_NAMES", "folderNames"),
        ("OPEN_FOLDER_NAMES", "folderNamesExpanded"),
    ] {
        let mut entries = BTreeMap::new();
        for (name, value) in theme[key].as_object().unwrap() {
            let default = value.as_str().unwrap();
            let light = theme["light"][key][name].as_str().unwrap_or(default);
            entries.insert(name.to_lowercase(), (ids[default], ids[light]));
        }
        writeln!(code, "static {table}: Associations = &[")?;
        for (name, (default, light)) in entries {
            writeln!(code, "({name:?}, {default}, {light}),")?;
        }
        code.push_str("];\n");
    }
    fs::write(out.join("file_icons.bin"), data)?;
    fs::write(out.join("file_icons.rs"), code)?;
    Ok(())
}

fn label(id: &str) -> String {
    let id = id.trim_end_matches("_light");
    let name = id.trim_end_matches("-open");
    let mut label = match name {
        "folder-src" => "Source folder".to_owned(),
        "cpp" => "C++".to_owned(),
        "csharp" => "C#".to_owned(),
        "javascript" => "JavaScript".to_owned(),
        "typescript" => "TypeScript".to_owned(),
        "typescript-def" => "TypeScript declaration".to_owned(),
        "react_ts" => "React TypeScript".to_owned(),
        "css" | "hcl" | "html" | "json" | "sql" | "svg" | "toml" | "xml" | "yaml" => {
            name.to_ascii_uppercase()
        }
        _ => match name.strip_prefix("folder-") {
            Some(kind) => format!("{kind} folder"),
            None => name.to_owned(),
        },
    };
    if name != id {
        label.push_str(" (open)");
    }
    label[..1].make_ascii_uppercase();
    label.replace(['-', '_'], " ")
}
