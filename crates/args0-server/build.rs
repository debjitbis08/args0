use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn collect_entries(
    base: &Path,
    cur: &Path,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            dirs.push(path.clone());
            collect_entries(base, &path, dirs, files)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(base)
                .expect("walked path should be inside base");
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let abs = path.canonicalize().unwrap_or(path);
            files.push((rel_posix, abs));
        }
    }
    Ok(())
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("../../web/dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_file = out_dir.join("embedded_web.rs");

    println!("cargo:rerun-if-changed={}", dist_dir.display());
    println!("cargo:rerun-if-env-changed=ARGS0_SKIP_EMBED_WEB");

    let skip_embed = env::var("ARGS0_SKIP_EMBED_WEB").as_deref() == Ok("1");
    let index_path = dist_dir.join("index.html");

    if !skip_embed && index_path.is_file() {
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect_entries(&dist_dir, &dist_dir, &mut dirs, &mut files)
            .expect("failed walking web/dist");

        dirs.sort();
        for dir in &dirs {
            println!("cargo:rerun-if-changed={}", dir.display());
        }

        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, abs) in &files {
            println!("cargo:rerun-if-changed={}", abs.display());
        }

        let mut code = String::new();
        code.push_str(&format!("pub const FILE_COUNT: usize = {};\n\n", files.len()));
        code.push_str("pub fn get(path: &str) -> Option<&'static [u8]> {\n");
        code.push_str("    match path {\n");
        for (rel, abs) in &files {
            let rel_lit = format!("{:?}", rel);
            let abs_lit = format!("{:?}", abs.to_string_lossy().as_ref());
            code.push_str(&format!(
                "        {rel_lit} => Some(include_bytes!({abs_lit})),\n"
            ));
        }
        code.push_str("        _ => None,\n");
        code.push_str("    }\n");
        code.push_str("}\n");

        fs::write(&out_file, code).expect("failed writing embedded_web.rs");
    } else {
        let code = "\
pub const FILE_COUNT: usize = 0;

pub fn get(_path: &str) -> Option<&'static [u8]> {
    None
}
";
        fs::write(&out_file, code).expect("failed writing empty embedded_web.rs");
    }
}
