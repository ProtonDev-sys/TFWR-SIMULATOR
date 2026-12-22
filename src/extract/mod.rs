use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use tfwr_sim::{
    assets::{Catalogue, SourceBinding},
    run,
};

mod layout;

const DATA_FOLDER: &str = "TheFarmerWasReplaced_Data";
const GAME_FOLDER: &str = "The Farmer Was Replaced";
const EXTERNALS: &[&str] = &[
    "globalgamemanagers.assets",
    "sharedassets0.assets",
    "unity default resources",
];

pub(crate) struct Bundle {
    pub data: PathBuf,
    pub binding: PathBuf,
}

impl Bundle {
    /// Opens and verifies the bundle.
    pub fn load(
        assets_dir: Option<&Path>,
        game_root: Option<&Path>,
    ) -> Result<Arc<Catalogue>, String> {
        let directory = assets_dir.map_or_else(default_bundle_dir, Path::to_owned);
        let bundle = Self::in_directory(&directory);
        // Reading files takes no longer than asking whether they are there.
        if game_root.is_none()
            && let Ok(data) = fs::read(&bundle.data)
            && let Ok(binding) = fs::read(&bundle.binding)
        {
            return run::load_texts(data, &binding);
        }
        let bundle = bundle.opened(game_root)?;
        run::load_bundle(&bundle.data, &bundle.binding)
    }

    pub fn open(assets_dir: Option<&Path>, game_root: Option<&Path>) -> Result<Self, String> {
        let directory = assets_dir.map_or_else(default_bundle_dir, Path::to_owned);
        Self::in_directory(&directory).opened(game_root)
    }

    /// Extracts it first if it is not there, or if the game's place is given.
    fn opened(self, game_root: Option<&Path>) -> Result<Self, String> {
        if game_root.is_some() || !self.data.is_file() || !self.binding.is_file() {
            self.refresh(game_root)?;
        }
        Ok(self)
    }

    pub fn refresh_at(
        assets_dir: Option<&Path>,
        game_root: Option<&Path>,
    ) -> Result<PathBuf, String> {
        let directory = assets_dir.map_or_else(default_bundle_dir, Path::to_owned);
        Self::in_directory(&directory).refresh(game_root)?;
        Ok(directory)
    }

    fn in_directory(directory: &Path) -> Self {
        Self {
            data: directory.join("data.json"),
            binding: directory.join("binding.json"),
        }
    }

    fn refresh(&self, game_root: Option<&Path>) -> Result<(), String> {
        let root = find_game_root(game_root)?;
        let (assets, binding) = extract(&root.join(DATA_FOLDER))?;
        let directory = self.data.parent().expect("bundle directory");
        fs::create_dir_all(directory)
            .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
        write_atomic(&self.data, &assets)?;
        write_atomic(&self.binding, &binding)
    }
}

fn default_bundle_dir() -> PathBuf {
    if let Some(explicit) = env::var_os("TFWR_ASSETS_DIR").filter(|value| !value.is_empty()) {
        return explicit.into();
    }
    let project = PathBuf::from(".tfwr");
    if project.is_dir() {
        return project;
    }
    if cfg!(windows)
        && let Some(local) = env::var_os("LOCALAPPDATA")
    {
        return PathBuf::from(local).join("TFWR-SIMULATOR");
    }
    if let Some(cache) = env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        PathBuf::from(cache).join("tfwr-simulator")
    } else if let Some(home) = env::var_os("HOME") {
        PathBuf::from(home).join(".cache/tfwr-simulator")
    } else {
        project
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    const DIGITS: &[u8] = b"0123456789abcdef";
    for byte in digest {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    hex
}

fn find_game_root(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(root) = explicit.map(Path::to_owned).or_else(|| {
        env::var_os("TFWR_GAME_ROOT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }) {
        let path = platform_path(root.into_os_string());
        let root = if path.file_name() == Some(OsStr::new(DATA_FOLDER)) {
            path.parent().unwrap_or(&path).to_owned()
        } else {
            path
        };
        if root.join(DATA_FOLDER).is_dir() {
            return Ok(root);
        }
        return Err(format!("no {DATA_FOLDER} in {}", root.display()));
    }

    let mut steam_roots = Vec::new();
    if let Some(program_files) = env::var_os("ProgramFiles(x86)") {
        steam_roots.push(PathBuf::from(program_files).join("Steam"));
    }
    if cfg!(windows) {
        steam_roots.push(PathBuf::from("C:/Program Files (x86)/Steam"));
    } else {
        steam_roots.push(PathBuf::from("/mnt/c/Program Files (x86)/Steam"));
    }
    if let Some(home) = env::var_os("HOME") {
        let home = PathBuf::from(home);
        for relative in [
            ".local/share/Steam",
            ".steam/steam",
            ".var/app/com.valvesoftware.Steam/.local/share/Steam",
        ] {
            steam_roots.push(home.join(relative));
        }
    }

    for steam in steam_roots {
        let libraries =
            fs::read_to_string(steam.join("steamapps/libraryfolders.vdf")).unwrap_or_default();
        for library in std::iter::once(steam).chain(library_paths(&libraries)) {
            let root = library.join("steamapps/common").join(GAME_FOLDER);
            if root.join(DATA_FOLDER).is_dir() {
                return Ok(root);
            }
        }
    }
    Err(format!(
        "{GAME_FOLDER} was not found. Pass --game-root with its Steam installation folder."
    ))
}

fn library_paths(contents: &str) -> impl Iterator<Item = PathBuf> + '_ {
    contents.lines().filter_map(|line| {
        let path = line
            .trim()
            .strip_prefix("\"path\"")?
            .trim()
            .strip_prefix('"')?
            .strip_suffix('"')?;
        Some(platform_path(path.replace("\\\\", "\\").into()))
    })
}

fn platform_path(path: OsString) -> PathBuf {
    if cfg!(unix)
        && let Some(text) = path.to_str()
        && let [drive, b':', b'\\' | b'/', ..] = text.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        let drive = char::from(drive.to_ascii_lowercase());
        return PathBuf::from(format!("/mnt/{drive}/{}", text[3..].replace('\\', "/")));
    }
    path.into()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(|error| error.to_string())?;
    let scratch = path.with_extension(format!("{:016x}.tmp", u64::from_le_bytes(random)));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&scratch)
        .map_err(|error| format!("cannot create {}: {error}", scratch.display()))?;
    let written = file.write_all(bytes);
    drop(file);
    let result = written.and_then(|()| fs::rename(&scratch, path));
    if result.is_err() {
        let _ = fs::remove_file(&scratch);
    }
    result.map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn extract(directory: &Path) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut objects = Vec::new();
    let mut game_hashes = std::collections::BTreeMap::new();
    let (asset_files, code_files) = layout::FILES.split_at(layout::FILES.len() - 2);
    for file in code_files.iter().chain(asset_files) {
        let path = directory.join(file.name);
        let bytes =
            fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let actual = digest(&bytes);
        if actual != file.sha256 {
            return Err(format!(
                "{} differs from supported Steam build 26732695. Use --assets-dir for a previously extracted bundle.",
                path.display()
            ));
        }
        game_hashes.insert(file.name.to_owned(), actual);
        objects.extend(read_records(file, &bytes)?);
    }
    let version = layout::UNITY_VERSION;
    let assets = serde_json::to_vec(&json!({
        "unity_version": version,
        "hashes": game_hashes,
        "objects": objects,
    }))
    .map_err(|error| error.to_string())?;
    let asset_sha256 = digest(&assets);
    Catalogue::from_bytes(
        &assets,
        &SourceBinding {
            asset_sha256: asset_sha256.clone(),
            unity_version: version.to_owned(),
            game_hashes: game_hashes.clone(),
        },
    )
    .map_err(|error| format!("extracted catalogue: {error}"))?;
    let binding = serde_json::to_vec_pretty(&json!({
        "asset_sha256": asset_sha256,
        "unity_version": version,
        "game_hashes": game_hashes,
    }))
    .map_err(|error| error.to_string())?;
    Ok((assets, binding))
}

fn read_records(file: &AssetFile, bytes: &[u8]) -> Result<Vec<Value>, String> {
    file.records
        .iter()
        .map(|record| {
            let id = format!("{}:{}", file.name, record.path_id);
            let bytes = bytes
                .get(record.start..record.start + record.size)
                .ok_or_else(|| format!("record out of bounds in {id}"))?;
            let mut reader = Reader {
                file: file.name,
                bytes,
                cursor: 0,
            };
            let fields = reader
                .fields(record.layout.fields)
                .map_err(|error| format!("{id} ({}): {error}", record.layout.kind))?;
            if reader.cursor != bytes.len() {
                return Err(format!(
                    "{id}: expected {} bytes, read {}",
                    bytes.len(),
                    reader.cursor
                ));
            }
            let mut result = Map::new();
            result.insert("id".into(), Value::String(id));
            result.insert("type".into(), Value::from(record.layout.kind));
            result.insert("fields".into(), Value::Object(fields));
            Ok(Value::Object(result))
        })
        .collect()
}

struct AssetFile {
    name: &'static str,
    sha256: &'static str,
    records: &'static [RecordLocation],
}

struct RecordLocation {
    path_id: i64,
    start: usize,
    size: usize,
    layout: &'static Layout,
}

impl RecordLocation {
    const fn new(path_id: i64, start: usize, size: usize, layout: &'static Layout) -> Self {
        Self {
            path_id,
            start,
            size,
            layout,
        }
    }
}

struct Layout {
    kind: &'static str,
    fields: &'static [Field],
}

struct Field {
    name: &'static str,
    kind: Kind,
    aligned: bool,
}

impl Field {
    const fn new(name: &'static str, kind: Kind) -> Self {
        Self {
            name,
            kind,
            aligned: false,
        }
    }

    const fn aligned(name: &'static str, kind: Kind) -> Self {
        Self {
            name,
            kind,
            aligned: true,
        }
    }
}

enum Kind {
    I32,
    I8,
    U8,
    U16,
    F32,
    F64,
    String,
    Array(&'static Kind),
    Object(&'static [Field]),
    Pointer,
}

struct Reader<'a> {
    file: &'a str,
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8], String> {
        let end = self
            .cursor
            .checked_add(size)
            .ok_or("field offset overflow")?;
        let bytes = self.bytes.get(self.cursor..end).ok_or("truncated field")?;
        self.cursor = end;
        Ok(bytes)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().expect("fixed-length slice"))
    }

    fn align(&mut self) -> Result<(), String> {
        self.take((4 - self.cursor % 4) % 4)?;
        Ok(())
    }

    fn length(&mut self) -> Result<usize, String> {
        let length =
            usize::try_from(i32::from_le_bytes(self.fixed()?)).map_err(|_| "negative length")?;
        if length > self.bytes.len() - self.cursor {
            return Err("length exceeds remaining record".into());
        }
        Ok(length)
    }

    fn fields(&mut self, fields: &[Field]) -> Result<Map<String, Value>, String> {
        let mut result = Map::new();
        for field in fields {
            let value = self
                .value(&field.kind)
                .map_err(|error| format!("{}: {error}", field.name))?;
            if field.aligned {
                self.align()?;
            }
            result.insert(field.name.to_owned(), value);
        }
        Ok(result)
    }

    fn value(&mut self, kind: &Kind) -> Result<Value, String> {
        Ok(match kind {
            Kind::I8 => i8::from_le_bytes(self.fixed()?).into(),
            Kind::U8 => u8::from_le_bytes(self.fixed()?).into(),
            Kind::U16 => u16::from_le_bytes(self.fixed()?).into(),
            Kind::I32 => i32::from_le_bytes(self.fixed()?).into(),
            Kind::F32 => number(f64::from(f32::from_le_bytes(self.fixed()?)))?,
            Kind::F64 => number(f64::from_le_bytes(self.fixed()?))?,
            Kind::String => {
                let length = self.length()?;
                let bytes = self.take(length)?;
                let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
                self.align()?;
                text.into()
            }
            Kind::Array(item) => {
                let length = self.length()?;
                Value::Array(
                    (0..length)
                        .map(|_| self.value(item))
                        .collect::<Result<_, _>>()?,
                )
            }
            Kind::Object(fields) => Value::Object(self.fields(fields)?),
            Kind::Pointer => {
                let file = i32::from_le_bytes(self.fixed()?);
                let path = i64::from_le_bytes(self.fixed()?);
                if path == 0 {
                    return Ok(Value::Null);
                }
                let source = if file == 0 {
                    self.file
                } else {
                    let index = usize::try_from(file).map_err(|_| "invalid file index")? - 1;
                    EXTERNALS
                        .get(index)
                        .copied()
                        .ok_or("unknown external file")?
                };
                json!({"$ref": format!("{source}:{path}")})
            }
        })
    }
}

fn number(value: f64) -> Result<Value, String> {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(|| "non-finite number in asset".into())
}

#[cfg(test)]
mod tests {
    use super::{Reader, library_paths};

    #[test]
    fn steam_libraries_read_quoted_paths() {
        let text = r#""path" "D:\\Steam Library"
            "path" "/home/user/Steam2"
            "label" "ignored""#;
        let paths: Vec<_> = library_paths(text).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].to_string_lossy().ends_with("Steam Library"));
        assert!(paths[1].to_string_lossy().ends_with("Steam2"));
    }

    #[test]
    fn asset_reader_rejects_truncation() {
        let mut reader = Reader {
            file: "test",
            bytes: &[0; 3],
            cursor: 0,
        };
        assert!(reader.fixed::<4>().is_err());
        assert_eq!(reader.cursor, 0);
    }
}
