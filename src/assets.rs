//! Version-bound, lossless private asset catalogue. No game assets are embedded.
use crate::name::{ByName, Name};
use document::{Document, Entry, Field, Part};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    path::Path,
    sync::{Arc, OnceLock},
};

mod document;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetError(pub String);
impl fmt::Display for AssetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for AssetError {}
pub type Result<T> = std::result::Result<T, AssetError>;
pub const SUPPORTED_CORE_SHA256: &str =
    "f0efda7c138de8028b1769c121a4b5c17b6bb538aeae5a67d1881e7c4ebd7d25";
pub const SUPPORTED_UTILS_SHA256: &str =
    "1939c19ce4bca3ffa570a2db0f80f3117e6eba7a2a8f706c8aec2d0ed0edaf1d";
pub const CURRENT_CORE_SHA256: &str =
    "da7373f9a634a9a31aa069a1df0f85d970051de1c3df2d849e60bb2448c9f924";
pub const CURRENT_UTILS_SHA256: &str =
    "ff1a4622a364286a3a7e5e81a52768bc5eeb3a24f05dfe7ded7b1a7f7420e766";

/// A record of the asset file, or an object in one.
#[derive(Clone)]
pub struct Record {
    document: Arc<Document>,
    /// Of the whole record.
    id: Part,
    kind: Part,
    whole: Part,
    fields: Part,
}
impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (id, kind) = self.names();
        f.debug_struct("Record")
            .field("id", &id)
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}
impl Record {
    /// The ID of the whole record.
    pub fn id(&self) -> &str {
        self.document.text(self.id)
    }
    /// The type of the whole record.
    pub fn kind(&self) -> &str {
        self.document.text(self.kind)
    }
    /// The fields of this object as a JSON value.
    pub fn json(&self) -> serde_json::Value {
        self.document.json(Field::Object(self.fields))
    }
    fn part(&self, fields: Part) -> Self {
        Self {
            document: Arc::clone(&self.document),
            fields,
            ..*self
        }
    }
    fn keys(&self) -> impl Iterator<Item = &str> {
        let entries = self.document.entries(self.fields).iter();
        entries.map(|entry| self.document.text(entry.key))
    }
    /// What errors call this object, by the way to it through the record.
    fn names(&self) -> (String, String) {
        fn find(record: &Record, at: Part, id: &str, kind: &str) -> Option<(String, String)> {
            if at == record.fields {
                return Some((id.into(), kind.into()));
            }
            let document = &record.document;
            document.entries(at).iter().find_map(|entry| {
                let key = document.text(entry.key);
                match entry.value {
                    Field::Object(part) => find(
                        record,
                        part,
                        &format!("{id}.{key}"),
                        &format!("{kind}.{key}"),
                    ),
                    Field::Array(part) => {
                        let mut entries = document.entries(part).iter().enumerate();
                        entries.find_map(|(index, entry)| {
                            let Field::Object(part) = entry.value else {
                                return None;
                            };
                            let (id, kind) = match key {
                                "multiUnlockCost" => (format!("{id}:{index}"), "ItemBlock"),
                                "bands" => (format!("{id}.bands[{index}]"), "Band"),
                                _ => (format!("{id}[{index}]"), "SerializableItem"),
                            };
                            find(record, part, &id, kind)
                        })
                    }
                    _ => None,
                }
            })
        }
        find(self, self.whole, self.id(), self.kind()).unwrap_or_default()
    }
    #[cold]
    fn error(&self, key: &str, expected: &str) -> AssetError {
        let (id, kind) = self.names();
        AssetError(format!("{kind} {id}: field {key:?} must be {expected}"))
    }
    fn get(&self, key: &str) -> Option<Field> {
        self.document.get(self.fields, key)
    }
    fn field(&self, key: &str) -> Result<Field> {
        self.get(key).ok_or_else(|| self.error(key, "present"))
    }
    pub fn string(&self, key: &str) -> Result<&str> {
        let field = self.field(key)?;
        self.document
            .str(field)
            .ok_or_else(|| self.error(key, "a string"))
    }
    pub fn boolean(&self, key: &str) -> Result<bool> {
        let field = self.field(key)?;
        match (field, self.document.integer(field)) {
            (Field::Bool(value), _) => Ok(value),
            (_, Some(0)) => Ok(false),
            (_, Some(1)) => Ok(true),
            _ => Err(self.error(key, "a boolean or 0/1")),
        }
    }
    pub fn number_text(&self, key: &str) -> Result<&str> {
        match self.field(key)? {
            Field::Number(text) => Ok(self.document.text(text)),
            _ => Err(self.error(key, "a number")),
        }
    }
    /// Native extraction writes Python's shortest round-trip representation of
    /// the serialized binary value. Nearest parsing recovers that original value,
    /// including signed zero; the historical Mono JSON adapter is not the target.
    pub fn number_native(&self, key: &str) -> Result<f64> {
        let field = self.field(key)?;
        self.document
            .float(field)
            .ok_or_else(|| self.error(key, "a finite native binary64 number"))
    }
    pub fn number_legacy(&self, key: &str) -> Result<f64> {
        crate::decimal::parse(self.number_text(key)?)
            .filter(|value| value.is_finite())
            .ok_or_else(|| self.error(key, "a finite legacy-adapter binary64 number"))
    }
    pub fn number(&self, key: &str) -> Result<f64> {
        self.number_native(key)
    }
    pub fn single(&self, key: &str) -> Result<f32> {
        let value = self.number(key)? as f32;
        if value.is_finite() {
            Ok(value)
        } else {
            Err(self.error(key, "a finite binary32 number"))
        }
    }
    fn int32(&self, field: Field) -> Option<i32> {
        i32::try_from(self.document.integer(field)?).ok()
    }
    pub fn integer(&self, key: &str) -> Result<i32> {
        let field = self.field(key)?;
        self.int32(field)
            .ok_or_else(|| self.error(key, "a signed 32-bit integer"))
    }
    fn array(&self, key: &str) -> Result<&[Entry]> {
        match self.field(key)? {
            Field::Array(part) => Ok(self.document.entries(part)),
            _ => Err(self.error(key, "an array")),
        }
    }
    /// The elements of an array: None for each that is not an object.
    pub fn records(&self, key: &str) -> Result<impl Iterator<Item = Option<Self>>> {
        let entries = self.array(key)?.iter();
        Ok(entries.map(|entry| match entry.value {
            Field::Object(part) => Some(self.part(part)),
            _ => None,
        }))
    }
    pub fn strings(&self, key: &str) -> Result<Vec<String>> {
        self.array(key)?
            .iter()
            .map(|entry| {
                self.document
                    .str(entry.value)
                    .map(str::to_owned)
                    .ok_or_else(|| self.error(key, "a string array"))
            })
            .collect()
    }
    pub fn integers(&self, key: &str) -> Result<Vec<i32>> {
        self.array(key)?
            .iter()
            .map(|entry| {
                self.int32(entry.value)
                    .ok_or_else(|| self.error(key, "an int32 array"))
            })
            .collect()
    }
    pub fn object(&self, key: &str) -> Result<Self> {
        match self.field(key)? {
            Field::Object(part) => Ok(self.part(part)),
            _ => Err(self.error(key, "an object")),
        }
    }
    pub fn reference(&self, key: &str) -> Result<Option<&str>> {
        let target = match self.field(key)? {
            Field::Null => return Ok(None),
            Field::Object(part) if part.len() == 1 => self.document.get(part, "$ref"),
            _ => None,
        };
        target
            .and_then(|target| self.document.str(target))
            .map(Some)
            .ok_or_else(|| self.error(key, "a $ref or null"))
    }
    pub fn optional_strings(&self, key: &str) -> Result<Option<Vec<String>>> {
        match self.field(key)? {
            Field::Null => Ok(None),
            _ => self.strings(key).map(Some),
        }
    }
    pub fn optional_integers(&self, key: &str) -> Result<Option<Vec<i32>>> {
        match self.field(key)? {
            Field::Null => Ok(None),
            _ => self.integers(key).map(Some),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DlcType {
    None,
    Mining,
}
impl DlcType {
    pub fn mask(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Mining => 1,
        }
    }
    pub fn allowed(self, mask: u32) -> bool {
        self == Self::None || mask & self.mask() != 0
    }
    fn from_record(record: &Record) -> Result<Self> {
        match record.integer("dlc")? {
            0 => Ok(Self::None),
            1 => Ok(Self::Mining),
            other => Err(AssetError(format!("unsupported DLC value {other}"))),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cost {
    pub amounts: Vec<f64>,
}
#[derive(Clone, Debug)]
pub struct ItemDef {
    #[cfg(feature = "ordinary-farm")]
    pub track_rate: bool,
    #[cfg(feature = "ordinary-farm")]
    pub track_total: bool,
    pub id: usize,
    pub name: String,
    pub priority: f32,
    pub enabled: bool,
    pub dlc: DlcType,
    pub record: Record,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntityClass {
    Entity,
    Growable,
    Tree,
    Pumpkin,
    Sunflower,
    Cactus,
    DeadPumpkin,
    UndergroundTreasure,
    Dynamite,
    Rice,
    Bamboo,
    Apple,
    Dinosaur,
    Hedge,
    Treasure,
    Unknown,
}
impl EntityClass {
    fn of(class_name: &str) -> Self {
        match class_name {
            "Entity" => Self::Entity,
            "Growable" | "BushPlant" => Self::Growable,
            "TreePlant" => Self::Tree,
            "Pumpkin" => Self::Pumpkin,
            "Sunflower" => Self::Sunflower,
            "Cactus" => Self::Cactus,
            "DeadPumpkin" => Self::DeadPumpkin,
            "UndergroundTreasure" => Self::UndergroundTreasure,
            "Dynamite" => Self::Dynamite,
            "Rice" => Self::Rice,
            "Bamboo" => Self::Bamboo,
            "Apple" => Self::Apple,
            "Dinosaur" => Self::Dinosaur,
            "HedgePlant" => Self::Hedge,
            "Treasure" => Self::Treasure,
            _ => Self::Unknown,
        }
    }
}
#[derive(Clone, Debug)]
pub struct EntityDef {
    pub id: usize,
    pub name: String,
    pub class_name: String,
    pub class: EntityClass,
    pub dlc: DlcType,
    pub grow_time_mean: f32,
    pub grow_time_deviation: f32,
    pub drop_item: Option<usize>,
    pub drop_amount: f64,
    pub yield_upgrade: String,
    pub cost: Cost,
    pub placeable_on: Vec<Name>,
    pub can_be_swapped: bool,
    pub vertical_growth: bool,
    pub can_have_companion: bool,
    pub random_rotation: bool,
    pub can_be_planted: bool,
    pub can_be_overplanted: bool,
    pub can_be_weird: bool,
    pub mesh_count: usize,
    pub goo_mesh_count: usize,
    pub record: Record,
}
#[derive(Clone, Debug)]
pub struct GroundDef {
    pub id: usize,
    pub name: String,
    pub key: Name,
    pub is_treasure_map: bool,
    pub is_mushroom: bool,
    pub name_hash: i32,
    pub controller: String,
    pub dlc: DlcType,
    pub max_hardness: i32,
    pub stability: i32,
    pub autodestroy_when_dug_beside: bool,
    pub is_tillable: bool,
    pub is_pushable: bool,
    pub allowed_to_place_manually: bool,
    pub yield_multiplier_for_growables: f32,
    pub drop_item: Option<usize>,
    pub drop_amount: f64,
    pub yield_upgrade: String,
    pub record: Record,
}
#[derive(Clone, Debug)]
pub struct UnlockDef {
    pub id: usize,
    pub name: String,
    pub parent_unlock: String,
    pub unlock_names: Vec<String>,
    pub unlocked_hat: String,
    pub gain_resource: String,
    pub additional_requirement: Option<(String, i32)>,
    pub cost: Cost,
    pub multi_costs: Vec<Cost>,
    pub multi_factor: f32,
    pub additive_percent_start: f32,
    pub additive_percent_factor: f32,
    pub max_level: i32,
    pub order: i32,
    pub dlc: DlcType,
    pub enabled: bool,
    pub record: Record,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaderboardType {
    None,
    Simulation,
    Reset,
    FarmResources,
}
#[derive(Clone, Debug)]
pub struct BoardDef {
    pub id: usize,
    pub name: String,
    pub steam_name: String,
    pub board_type: LeaderboardType,
    pub start_items: Cost,
    pub goal_items: Cost,
    pub everything_unlocked: bool,
    pub single_drone: bool,
    pub dlc: DlcType,
    pub fully_generate_underground: bool,
    pub whitelist: Option<Vec<String>>,
    pub pretended_chunks: Option<Vec<i32>>,
    pub pretended_depths: Option<Vec<i32>>,
    pub record: Record,
}
#[derive(Clone, Debug)]
pub struct HatDef {
    pub id: usize,
    pub name: String,
    pub key: Name,
    pub class_name: String,
    pub hidden: bool,
    pub dlc: DlcType,
    pub prevent_wrapping: bool,
    pub prevent_hover: bool,
    pub rotate_drone_to_move: bool,
    pub record: Record,
}
#[derive(Clone, Debug)]
pub struct FeatureDef {
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub priority: i32,
    pub only_first_loop_chunk: bool,
    pub chunk_whitelist: Vec<i32>,
    pub chunk_blacklist: Vec<i32>,
    pub loop_unlock: String,
    pub jump_unlock: String,
    pub record: Record,
}

#[derive(Clone, Debug)]
pub struct SourceBinding {
    pub asset_sha256: String,
    pub game_hashes: BTreeMap<String, String>,
    pub unity_version: String,
}
#[derive(Clone, Debug)]
pub struct Catalogue {
    pub binding: SourceBinding,
    pub(crate) current_game_rules: bool,
    pub records: Vec<Record>,
    pub items: Vec<ItemDef>,
    pub entities: BTreeMap<String, Arc<EntityDef>>,
    pub entity_defs: Vec<Arc<EntityDef>>,
    pub grounds: BTreeMap<String, Arc<GroundDef>>,
    pub ground_defs: Vec<Arc<GroundDef>>,
    pub unlocks: BTreeMap<String, UnlockDef>,
    pub boards: BTreeMap<String, BoardDef>,
    pub hats: BTreeMap<String, Arc<HatDef>>,
    grounds_by_name: ByName<Arc<GroundDef>>,
    hats_by_name: ByName<Arc<HatDef>>,
    pub features: Vec<FeatureDef>,
    pub design: Record,
    pub drone: Record,
    pub entity_order: Vec<String>,
    pub ground_order: Vec<String>,
    pub unlock_order: Vec<String>,
    pub board_order: Vec<String>,
    pub hat_order: Vec<String>,
    item_ids: crate::fxhash::FxHashMap<String, usize>,
    record_ids: crate::fxhash::FxHashMap<String, usize>,
    dlc_keys: crate::fxhash::FxHashMap<String, DlcType>,
    prospect_costs: [OnceLock<Result<crate::stock::Stock>>; 2],
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn schema(record: &Record, fields: &str) -> Result<()> {
    let expected = || {
        "m_GameObject m_Enabled m_Script m_Name"
            .split_whitespace()
            .chain(fields.split_whitespace())
    };
    // Extraction writes them in this order.
    if record.keys().eq(expected()) {
        return Ok(());
    }
    let expected: std::collections::BTreeSet<_> = expected().collect();
    if record.fields.len() != expected.len() || record.keys().any(|key| !expected.contains(key)) {
        let (id, kind) = record.names();
        return Err(AssetError(format!(
            "{kind} {id}: unsupported serialized schema; expected {expected:?}, found {:?}",
            record.keys().collect::<Vec<_>>()
        )));
    }
    Ok(())
}

fn validate_references(document: &Document, field: Field) -> Result<()> {
    let (Field::Array(part) | Field::Object(part)) = field else {
        return Ok(());
    };
    if matches!(field, Field::Object(_))
        && let Some(target) = document.get(part, "$ref")
    {
        if part.len() != 1 || document.str(target).is_none_or(str::is_empty) {
            return Err(AssetError("malformed serialized reference".into()));
        }
        return Ok(());
    }
    for entry in document.entries(part) {
        validate_references(document, entry.value)?;
    }
    Ok(())
}

impl Catalogue {
    pub fn load(path: impl AsRef<Path>, binding: &SourceBinding) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|error| AssetError(error.to_string()))?;
        Self::from_vec(bytes, binding)
    }
    pub fn from_bytes(bytes: &[u8], binding: &SourceBinding) -> Result<Self> {
        Self::from_vec(bytes.to_vec(), binding)
    }
    pub fn from_vec(bytes: Vec<u8>, binding: &SourceBinding) -> Result<Self> {
        if !binding.asset_sha256.eq_ignore_ascii_case(&digest(&bytes)) {
            return Err(AssetError(
                "asset data SHA-256 differs from expected binding".into(),
            ));
        }
        let document = Document::read(bytes).map_err(|error| AssetError(error.to_string()))?;
        let Field::Object(root) = document.root else {
            return Err(AssetError("asset root must be an object".into()));
        };
        let [Some(unity_version), Some(hashes), Some(objects)] =
            ["unity_version", "hashes", "objects"].map(|key| document.get(root, key))
        else {
            return Err(AssetError("unsupported asset envelope".into()));
        };
        if root.len() != 3 {
            return Err(AssetError("unsupported asset envelope".into()));
        }
        if document.str(unity_version) != Some(binding.unity_version.as_str()) {
            return Err(AssetError(
                "Unity version differs from expected binding".into(),
            ));
        }
        let Field::Object(hashes) = hashes else {
            return Err(AssetError("asset source hashes missing".into()));
        };
        let required = [
            "resources.assets",
            "sharedassets0.assets",
            "globalgamemanagers.assets",
            "level0",
            "Managed/Core.dll",
            "Managed/Utils.dll",
        ];
        if hashes.len() != required.len() || binding.game_hashes.len() != required.len() {
            return Err(AssetError(
                "complete original asset/Core/Utils hash binding is required".into(),
            ));
        }
        for key in required {
            let actual = document
                .get(hashes, key)
                .and_then(|hash| document.str(hash))
                .ok_or_else(|| AssetError(format!("missing original hash {key}")))?;
            let expected = binding
                .game_hashes
                .get(key)
                .ok_or_else(|| AssetError(format!("expected original hash missing: {key}")))?;
            if actual.len() != 64
                || !actual.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !actual.eq_ignore_ascii_case(expected)
            {
                return Err(AssetError(format!(
                    "original source binding mismatch: {key}"
                )));
            }
        }
        let matches_code = |core, utils| {
            binding.game_hashes["Managed/Core.dll"].eq_ignore_ascii_case(core)
                && binding.game_hashes["Managed/Utils.dll"].eq_ignore_ascii_case(utils)
        };
        let current_game_rules = matches_code(CURRENT_CORE_SHA256, CURRENT_UTILS_SHA256);
        if !current_game_rules && !matches_code(SUPPORTED_CORE_SHA256, SUPPORTED_UTILS_SHA256) {
            return Err(AssetError(
                "game code version is not audited by this engine build".into(),
            ));
        }
        let Field::Array(objects) = objects else {
            return Err(AssetError("asset objects must be an array".into()));
        };
        let document = Arc::new(document);
        let mut records = Vec::with_capacity(objects.len());
        let mut record_ids = crate::fxhash::FxHashMap::default();
        record_ids.reserve(objects.len());
        for object in document.entries(objects) {
            let Field::Object(object) = object.value else {
                return Err(AssetError("asset record must be object".into()));
            };
            if object.len() != 3 {
                return Err(AssetError("unsupported asset record envelope".into()));
            }
            let id = match document.get(object, "id") {
                Some(Field::Text(id)) if id.len() > 0 => id,
                _ => return Err(AssetError("asset ID missing".into())),
            };
            let Some(Field::Text(kind)) = document.get(object, "type") else {
                return Err(AssetError("asset type missing".into()));
            };
            let Some(Field::Object(fields)) = document.get(object, "fields") else {
                return Err(AssetError("serialized fields missing".into()));
            };
            validate_references(&document, Field::Object(fields))?;
            let name = document.text(id);
            if record_ids.insert(name.to_owned(), records.len()).is_some() {
                return Err(AssetError(format!("duplicate asset ID {name}")));
            }
            records.push(Record {
                document: Arc::clone(&document),
                id,
                kind,
                whole: fields,
                fields,
            });
        }
        let mut item_records: Vec<_> = records
            .iter()
            .filter(|record| record.kind() == "ItemSO")
            .cloned()
            .collect();
        for record in &item_records {
            schema(
                record,
                "itemName description docs mesh iconRotation trackStats trackTotalStats dlc enabled priority",
            )?;
            record.single("priority")?;
        }
        item_records.sort_by(|a, b| {
            a.single("priority")
                .unwrap()
                .partial_cmp(&b.single("priority").unwrap())
                .unwrap()
        });
        let mut items = vec![];
        let mut item_ids = crate::fxhash::FxHashMap::default();
        for (id, record) in item_records.into_iter().enumerate() {
            let name = record.string("itemName")?.to_owned();
            if name.is_empty() || item_ids.insert(name.clone(), id).is_some() {
                return Err(AssetError(format!("invalid/duplicate item name {name:?}")));
            }
            items.push(ItemDef {
                #[cfg(feature = "ordinary-farm")]
                track_rate: record.boolean("trackStats")?,
                #[cfg(feature = "ordinary-farm")]
                track_total: record.boolean("trackTotalStats")?,
                id,
                name,
                priority: record.single("priority")?,
                enabled: record.boolean("enabled")?,
                dlc: DlcType::from_record(&record)?,
                record,
            });
        }
        if items.is_empty() {
            return Err(AssetError("item catalogue is empty".into()));
        }
        let designs: Vec<_> = records
            .iter()
            .filter(|record| record.kind() == "DesignConstants")
            .collect();
        let drones: Vec<_> = records
            .iter()
            .filter(|record| record.kind() == "DroneSO")
            .collect();
        if designs.len() != 1 || drones.len() != 1 {
            return Err(AssetError(
                "exactly one DesignConstants and DroneSO required".into(),
            ));
        }
        let mut catalogue = Self {
            binding: binding.clone(),
            current_game_rules,
            items,
            item_ids,
            record_ids,
            design: designs[0].clone(),
            drone: drones[0].clone(),
            entities: BTreeMap::new(),
            entity_defs: vec![],
            grounds: BTreeMap::new(),
            ground_defs: vec![],
            grounds_by_name: ByName::default(),
            hats_by_name: ByName::default(),
            unlocks: BTreeMap::new(),
            boards: BTreeMap::new(),
            hats: BTreeMap::new(),
            features: vec![],
            entity_order: vec![],
            ground_order: vec![],
            unlock_order: vec![],
            board_order: vec![],
            hat_order: vec![],
            dlc_keys: crate::fxhash::FxHashMap::default(),
            prospect_costs: Default::default(),
            records: records.clone(),
        };
        for record in records {
            catalogue.add_record(record)?;
        }
        catalogue.features.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| b.name.encode_utf16().cmp(a.name.encode_utf16()))
        });
        let mut feature_names = std::collections::BTreeSet::new();
        for feature in &catalogue.features {
            if !feature_names.insert(feature.name.clone()) {
                return Err(AssetError(format!(
                    "duplicate feature name {}",
                    feature.name
                )));
            }
        }
        catalogue.build_dlc_keys()?;
        catalogue.validate_semantic_references()?;
        Ok(catalogue)
    }
    pub fn item_id(&self, name: &str) -> Result<usize> {
        self.item_ids
            .get(name)
            .copied()
            .ok_or_else(|| AssetError(format!("unknown item {name:?}")))
    }
    pub fn item_id_optional(&self, name: &str) -> Option<usize> {
        self.item_ids.get(name).copied()
    }
    pub fn record(&self, id: &str) -> Result<&Record> {
        self.record_ids
            .get(id)
            .map(|index| &self.records[*index])
            .ok_or_else(|| AssetError(format!("unresolved semantic reference {id}")))
    }
    pub fn dlc_for_key(&self, key: &str) -> DlcType {
        self.dlc_keys.get(key).copied().unwrap_or(DlcType::None)
    }
    pub fn resource_id(&self, category: u8, name: &str) -> Result<usize> {
        let id = match category {
            0 => self.item_id_optional(name),
            1 => self.entities.get(name).map(|value| value.id),
            2 => self.grounds.get(name).map(|value| value.id),
            3 => self.unlocks.get(name).map(|value| value.id),
            4 => self.boards.get(name).map(|value| value.id),
            5 => self.hats.get(name).map(|value| value.id),
            _ => None,
        };
        id.ok_or_else(|| {
            AssetError(format!(
                "unknown resource category={category}, name={name:?}"
            ))
        })
    }
    pub fn resource_name(&self, category: u8, id: usize) -> Result<&str> {
        let name = match category {
            0 => self.items.get(id).map(|value| value.name.as_str()),
            1 => self.entity_order.get(id).map(String::as_str),
            2 => self.ground_order.get(id).map(String::as_str),
            3 => self.unlock_order.get(id).map(String::as_str),
            4 => self.board_order.get(id).map(String::as_str),
            5 => self.hat_order.get(id).map(String::as_str),
            _ => None,
        };
        name.ok_or_else(|| AssetError(format!("unknown resource category={category}, id={id}")))
    }
    pub fn parser_environment(&self) -> crate::ast::Environment {
        use crate::ast::{BAGS, Environment};
        let mut environment = Environment::default();
        let mut add = |bag: &str, name: &str| {
            let bag = BAGS.iter().position(|known| *known == bag).unwrap();
            environment.members[bag].insert(name.into());
        };
        for item in &self.items {
            if item.enabled {
                add("Items", &item.name);
            }
        }
        for entity in self.entities.values() {
            add("Entities", &entity.name);
        }
        for ground in self.grounds.values() {
            add("Grounds", &ground.name);
        }
        for unlock in self.unlocks.values() {
            if unlock.enabled {
                add("Unlocks", &unlock.name);
            }
        }
        for board in self.boards.values() {
            add("Leaderboards", &board.name);
        }
        // Hidden hats are omitted from iteration but remain valid namespace lookups.
        for hat in self.hats.values() {
            add("Hats", &hat.name);
        }
        environment
    }
    #[inline]
    pub fn ground(&self, name: Name) -> Option<&GroundDef> {
        self.grounds_by_name.get(name).map(|ground| &**ground)
    }
    #[inline]
    pub fn hat(&self, name: Name) -> Option<&HatDef> {
        self.hats_by_name.get(name).map(|hat| &**hat)
    }
    pub(crate) fn prospect_cost(&self, quartz: bool) -> Result<&crate::stock::Stock> {
        self.prospect_costs[usize::from(quartz)]
            .get_or_init(|| {
                let balancing = self.design.object("balancingDesignConstants")?;
                let cost = balancing.object(if quartz {
                    "prospectQuartzCost"
                } else {
                    "prospectIronCost"
                })?;
                Ok(crate::stock::Stock {
                    items: self.cost(&cost)?.amounts,
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }
    pub fn cost(&self, record: &Record) -> Result<Cost> {
        if record.fields.len() != 1 || record.get("serializeList").is_none() {
            return Err(AssetError(format!(
                "{}: unsupported ItemBlock schema",
                record.names().0
            )));
        }
        let mut amounts = vec![0.0; self.items.len()];
        for entry in record.records("serializeList")? {
            let entry = entry.ok_or_else(|| AssetError("serialized item must be object".into()))?;
            if entry.fields.len() != 2 {
                return Err(AssetError("unsupported SerializableItem schema".into()));
            }
            let name = entry.string("name")?;
            let amount = entry.number("nr")?;
            let Some(mut id) = self.item_id_optional(name) else {
                continue;
            };
            // Original ItemBlock.Deserialize probes the next slot when the
            // target already holds a nonzero amount; it does not sum duplicates.
            for _ in 0..amounts.len() {
                if amounts[id] == 0.0 {
                    break;
                }
                id = (id + 1) % amounts.len();
            }
            amounts[id] = amount;
        }
        Ok(Cost { amounts })
    }
    fn add_record(&mut self, record: Record) -> Result<()> {
        match record.kind() {
            "ItemSO" => (),
            "EntitySO" => {
                schema(
                    &record,
                    "className objectName description docs color meshes gooMeshes canBeSwapped placeableOn harvestSound showUnclamped dlc verticalGrowth meanGrowTime growTimeDeviationPercent canHaveCompanion randomRotation canBePlanted canBeOverplanted canBeWeird dropItem dropAmount yieldUpgradeName cost",
                )?;
                let name = record.string("objectName")?.to_owned();
                let id = self.entity_order.len();
                let class_name: String = record.string("className")?.into();
                let class = EntityClass::of(&class_name);
                let value = EntityDef {
                    id,
                    name: name.clone(),
                    class_name,
                    class,
                    dlc: DlcType::from_record(&record)?,
                    grow_time_mean: record.single("meanGrowTime")?,
                    grow_time_deviation: record.single("growTimeDeviationPercent")?,
                    drop_item: self.item_id_optional(record.string("dropItem")?),
                    drop_amount: record.number("dropAmount")?,
                    yield_upgrade: record.string("yieldUpgradeName")?.into(),
                    cost: self.cost(&record.object("cost")?)?,
                    placeable_on: record
                        .optional_strings("placeableOn")?
                        .unwrap_or_default()
                        .iter()
                        .map(|name| Name::new(name))
                        .collect(),
                    can_be_swapped: record.boolean("canBeSwapped")?,
                    vertical_growth: record.boolean("verticalGrowth")?,
                    can_have_companion: record.boolean("canHaveCompanion")?,
                    random_rotation: record.boolean("randomRotation")?,
                    can_be_planted: record.boolean("canBePlanted")?,
                    can_be_overplanted: record.boolean("canBeOverplanted")?,
                    can_be_weird: record.boolean("canBeWeird")?,
                    mesh_count: record.array("meshes")?.len(),
                    goo_mesh_count: record.array("gooMeshes")?.len(),
                    record,
                };
                let arc = Arc::new(value);
                if name.is_empty() || self.entities.insert(name.clone(), arc.clone()).is_some() {
                    return Err(AssetError(format!("invalid/duplicate entity {name:?}")));
                }
                self.entity_defs.push(arc);
                self.entity_order.push(name);
            }
            "GroundSO" | "MushroomGroundSO" => {
                schema(
                    &record,
                    "objectName description docs dlc controller allowedToPlaceManually maxHardness stability autodestroyWhenDugBeside isTillable isPushable yieldMultiplierForGrowables dropItem dropAmount yieldUpgradeName matchSurroundingGroundColor isWhitelistedToSpreadGroundColor moreVisibleCavein colorGradient digSound decorations",
                )?;
                let name = record.string("objectName")?.to_owned();
                let id = self.ground_order.len();
                let name_hash = crate::value::string_hash(&name.encode_utf16().collect::<Vec<_>>());
                let value = GroundDef {
                    id,
                    name: name.clone(),
                    key: Name::new(&name),
                    is_treasure_map: record.string("controller")? == "TreasureMap",
                    is_mushroom: record.kind() == "MushroomGroundSO",
                    name_hash,
                    controller: record.string("controller")?.into(),
                    dlc: DlcType::from_record(&record)?,
                    max_hardness: record.integer("maxHardness")?,
                    stability: record.integer("stability")?,
                    autodestroy_when_dug_beside: record.boolean("autodestroyWhenDugBeside")?,
                    is_tillable: record.boolean("isTillable")?,
                    is_pushable: record.boolean("isPushable")?,
                    allowed_to_place_manually: record.boolean("allowedToPlaceManually")?,
                    yield_multiplier_for_growables: record.single("yieldMultiplierForGrowables")?,
                    drop_item: self.item_id_optional(record.string("dropItem")?),
                    drop_amount: record.number("dropAmount")?,
                    yield_upgrade: record.string("yieldUpgradeName")?.into(),
                    record,
                };
                let arc = Arc::new(value);
                if name.is_empty() || self.grounds.insert(name.clone(), arc.clone()).is_some() {
                    return Err(AssetError(format!("invalid/duplicate ground {name:?}")));
                }
                self.grounds_by_name.insert(arc.key, arc.clone());
                self.ground_defs.push(arc);
                self.ground_order.push(name);
            }
            "UnlockSO" => {
                schema(
                    &record,
                    "unlockName description docs mesh gainResource iconRotation displayCode unlocks parentUnlock additionalUnlockRequirement unlockedHat order unlockCost multiUnlockCost multiUnlockFactor multiUnlockDescr multiUnlockDescrMode additivePercentStart additivePercentFactor maxUnlockLevel dlc enabled",
                )?;
                let name = record.string("unlockName")?.to_owned();
                let id = self.unlock_order.len();
                let additional = record.object("additionalUnlockRequirement")?;
                let requirement = additional.string("unlockName")?.to_owned();
                let level = additional.integer("level")?;
                let mut multi_costs = vec![];
                for cost in record.records("multiUnlockCost")? {
                    let cost =
                        cost.ok_or_else(|| AssetError("multi cost must be object".into()))?;
                    multi_costs.push(self.cost(&cost)?);
                }
                let value = UnlockDef {
                    id,
                    name: name.clone(),
                    parent_unlock: record.string("parentUnlock")?.into(),
                    unlock_names: record.strings("unlocks")?,
                    unlocked_hat: record.string("unlockedHat")?.into(),
                    gain_resource: record.string("gainResource")?.into(),
                    additional_requirement: if requirement.is_empty() {
                        None
                    } else {
                        Some((requirement, level))
                    },
                    cost: self.cost(&record.object("unlockCost")?)?,
                    multi_costs,
                    multi_factor: record.single("multiUnlockFactor")?,
                    additive_percent_start: record.single("additivePercentStart")?,
                    additive_percent_factor: record.single("additivePercentFactor")?,
                    max_level: record.integer("maxUnlockLevel")?,
                    order: record.integer("order")?,
                    dlc: DlcType::from_record(&record)?,
                    enabled: record.boolean("enabled")?,
                    record,
                };
                if name.is_empty() || self.unlocks.insert(name.clone(), value).is_some() {
                    return Err(AssetError(format!("invalid/duplicate unlock {name:?}")));
                }
                self.unlock_order.push(name);
            }
            "LeaderboardSO" => {
                schema(
                    &record,
                    "leaderboardName steamLeaderboardName leaderboardType startItems everythingUnlocked singleDrone goalItems dlc fullyGenerateUnderground whitelistedGroundFeatureUnlocks pretendedFeatureChunks pretendedChunkDepths",
                )?;
                let name = record.string("leaderboardName")?.to_owned();
                let id = self.board_order.len();
                let board_type = match record.integer("leaderboardType")? {
                    0 => LeaderboardType::None,
                    1 => LeaderboardType::Simulation,
                    2 => LeaderboardType::Reset,
                    3 => LeaderboardType::FarmResources,
                    _ => return Err(AssetError("unsupported board type".into())),
                };
                let value = BoardDef {
                    id,
                    name: name.clone(),
                    steam_name: record.string("steamLeaderboardName")?.into(),
                    board_type,
                    start_items: self.cost(&record.object("startItems")?)?,
                    goal_items: self.cost(&record.object("goalItems")?)?,
                    everything_unlocked: record.boolean("everythingUnlocked")?,
                    single_drone: record.boolean("singleDrone")?,
                    dlc: DlcType::from_record(&record)?,
                    fully_generate_underground: record.boolean("fullyGenerateUnderground")?,
                    whitelist: record.optional_strings("whitelistedGroundFeatureUnlocks")?,
                    pretended_chunks: record.optional_integers("pretendedFeatureChunks")?,
                    pretended_depths: record.optional_integers("pretendedChunkDepths")?,
                    record,
                };
                if let Some(values) = &value.pretended_chunks
                    && value.whitelist.as_ref().map(Vec::len) != Some(values.len())
                {
                    return Err(AssetError(format!(
                        "board {name}: pretended chunk count differs from whitelist"
                    )));
                }
                if let Some(values) = &value.pretended_depths
                    && value.whitelist.as_ref().map(Vec::len) != Some(values.len())
                {
                    return Err(AssetError(format!(
                        "board {name}: pretended depth count differs from whitelist"
                    )));
                }
                if name.is_empty() || self.boards.insert(name.clone(), value).is_some() {
                    return Err(AssetError(format!("invalid/duplicate board {name:?}")));
                }
                self.board_order.push(name);
            }
            "HatSO" => {
                schema(
                    &record,
                    "className hatName hatMesh subMeshMaterials isGolden preventWrapping preventHover rotateDroneToMove droneFlyHeight hidden dlc sound1 sound2",
                )?;
                let name = record.string("hatName")?.to_owned();
                let id = self.hat_order.len();
                let value = Arc::new(HatDef {
                    id,
                    name: name.clone(),
                    key: Name::new(&name),
                    class_name: record.string("className")?.into(),
                    hidden: record.boolean("hidden")?,
                    dlc: DlcType::from_record(&record)?,
                    prevent_wrapping: record.boolean("preventWrapping")?,
                    prevent_hover: record.boolean("preventHover")?,
                    rotate_drone_to_move: record.boolean("rotateDroneToMove")?,
                    record,
                });
                self.hats_by_name.insert(value.key, value.clone());
                if name.is_empty() || self.hats.insert(name.clone(), value).is_some() {
                    return Err(AssetError(format!("invalid/duplicate hat {name:?}")));
                }
                self.hat_order.push(name);
            }
            "DesignConstants" => schema(
                &record,
                "caveIn vfx piggyBank farmRenderer cameraController balancingDesignConstants colors",
            )?,
            "DroneSO" => schema(
                &record,
                "dirtSound plantSound harvestSound pickupSound waterSound actionZCurve flipZCuve printZCurve printXCurve printRotationCurve petMoveXYCurve petMoveZCurve breakingBlockCurve extraPrintWidth characterPrintWidth charactersAtMaxPrintWidth",
            )?,
            kind if feature_schema(kind).is_some() => {
                let fields = format!(
                    "enabled onlyIncludeFirstChunkInGroundLoop chunkIndexWhitelist chunkIndexBlacklist priority associatedUnlockForGroundLoop associatedUnlockForJumpCommand {}",
                    feature_schema(kind).unwrap()
                );
                schema(&record, &fields)?;
                self.features.push(FeatureDef {
                    name: record.string("m_Name")?.into(),
                    kind: kind.into(),
                    enabled: record.boolean("enabled")?,
                    priority: record.integer("priority")?,
                    only_first_loop_chunk: record.boolean("onlyIncludeFirstChunkInGroundLoop")?,
                    chunk_whitelist: record.integers("chunkIndexWhitelist")?,
                    chunk_blacklist: record.integers("chunkIndexBlacklist")?,
                    loop_unlock: record.string("associatedUnlockForGroundLoop")?.into(),
                    jump_unlock: record.string("associatedUnlockForJumpCommand")?.into(),
                    record,
                });
            }
            "CycleOptionSO" | "KeyBindOptionSO" | "SliderOptionSO" | "DropdownOptionSO"
            | "SoundReferencesSO" | "ColorTheme" | "TradeSO" | "KeyBindOptionUI"
            | "TMPTextLocalizer" | "ColoredButton" | "TooltipAccessor" | "SliderOptionUI"
            | "DropdownOptionUI" | "CycleOptionUI" => (),
            other => {
                return Err(AssetError(format!(
                    "unsupported asset record type {other:?}"
                )));
            }
        }
        Ok(())
    }
    fn build_dlc_keys(&mut self) -> Result<()> {
        let mut keys = BTreeMap::new();
        let mut track = |dlc: DlcType, key: &str| {
            if !key.is_empty() && keys.get(key) != Some(&DlcType::None) {
                keys.insert(key.to_owned(), dlc);
            }
        };
        for item in &self.items {
            track(item.dlc, &item.name);
        }
        for entity in self.entities.values() {
            track(entity.dlc, &entity.name);
        }
        for ground in self.grounds.values() {
            track(ground.dlc, &ground.name);
        }
        for hat in self.hats.values() {
            track(hat.dlc, &hat.name);
        }
        for board in self.boards.values() {
            track(board.dlc, &board.name);
        }
        for unlock in self.unlocks.values() {
            track(unlock.dlc, &unlock.name);
            track(unlock.dlc, unlock.record.string("docs")?);
            for name in &unlock.unlock_names {
                track(unlock.dlc, name);
            }
        }
        self.dlc_keys = keys.into_iter().collect();
        Ok(())
    }
    fn validate_semantic_references(&self) -> Result<()> {
        for feature in &self.features {
            for key in [
                "ground",
                "coal",
                "topGround",
                "bottomGround",
                "oreGround",
                "pyramidFoundationGround",
                "strataGround",
                "mapGround",
            ] {
                if feature.record.get(key).is_some()
                    && let Some(id) = feature.record.reference(key)?
                {
                    let record = self.record(id)?;
                    if record.kind() != "GroundSO" && record.kind() != "MushroomGroundSO" {
                        return Err(AssetError(format!(
                            "feature {} references non-ground {id}",
                            feature.name
                        )));
                    }
                }
            }
        }
        let balancing = self.design.object("balancingDesignConstants")?;
        self.cost(&balancing.object("prospectIronCost")?)?;
        self.cost(&balancing.object("prospectQuartzCost")?)?;
        Ok(())
    }
}

fn feature_schema(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "Core.Content.WorldGen.AdditiveStabilityNoiseFeature" => "",
        "BlockFeature" => "probability sizeMin sizeMax ground",
        "ClayFeature" => {
            "algorithm startOffset randomStartOffsetMin randomStartOffsetMax ground seedPieceLongSideMin seedPieceLongSideMax seedPieceShortSide addTerracePieceCounterMin addTerracePieceCounterMax randomlyAddedTerracePieceMinLength randomlyAddedTerracePieceMaxLength terracePieceChance randomizeTerraceWidths noiseSamplingScale noiseHeightMultiplier"
        }
        "CoalFeature" => {
            "coal loopRelativeDepthStart loopRelativeDepthEnd veinCornerSkipChance sheetCountPerUnlock"
        }
        "SweeperStratumFeature" => "probability topGround bottomGround",
        "OreVeinFeature" => {
            "randomAdditionalVeinSizeMin randomAdditionalVeinSizeMax veinSize veinProbability oreGround"
        }
        "FullSizeFeature" => "probability heightMin heightMax ground",
        "Core.Content.WorldGen.HardPatchesFeature" => {
            "periodHorizontal periodVertical skipAllChance skipTileChance hardnessIncreaseFrequency baseHardness"
        }
        "Core.Content.WorldGen.LayeredGroundGenFeature" => "hardnessIncreaseFrequency bands",
        "MushroomFeature" => "probability heightMin heightMax typesMin typesMax",
        "Core.Content.WorldGen.PetrifiedPumpkinsFeature" => {
            "probability periodHorizontalSmall periodHorizontalLarge periodVertical skipSpawnChance largePumpkinChance topMiddleMesh topDiagonalMesh topCornerMesh sideCornerMeshL sideCornerMeshR sideEdgeMeshL sideEdgeMeshR straightMesh straightEdgeMesh"
        }
        "PyramidFeature" => "ground pyramidFoundationGround probability",
        "QuartzVeinFeature" => {
            "veinRollsPer4x4WorldSize veinChance randomAdditionalVeinSizeMin randomAdditionalVeinSizeMax changeNeedleXYChance veinSize oreGround"
        }
        "SpecialSoilsFeature" => {
            "startOffset randomStartOffsetMin randomStartOffsetMax ground probability noiseSamplingScale hillRange"
        }
        "TreasureMapFeature" => "probability strataGround mapGround",
        _ => return None,
    })
}
