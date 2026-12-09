//! Master table schemas and optional decrypted records recovered from each APK.

use std::{borrow::Cow, collections::HashMap, path::Path, sync::OnceLock};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{error::AppError, region::Region};

static GLOBAL_SCHEMA: OnceLock<SchemaIndex> = OnceLock::new();
static JP_SCHEMA: OnceLock<SchemaIndex> = OnceLock::new();

#[derive(Deserialize)]
struct RawSchema {
    region: Value,
    source: Value,
    client_version: Value,
    apk_sha256: Value,
    #[serde(default)]
    base_apk_sha256: Value,
    tables: Vec<Value>,
}

struct SchemaIndex {
    region: Value,
    source: Value,
    client_version: Value,
    apk_sha256: Value,
    base_apk_sha256: Value,
    tables: Vec<Value>,
    list_entries: Vec<Value>,
    by_name: HashMap<String, usize>,
}

impl SchemaIndex {
    fn from_str(raw_json: &str) -> Self {
        let raw: RawSchema =
            serde_json::from_str(raw_json).expect("bundled Master schema must be valid JSON");
        let mut by_name = HashMap::with_capacity(raw.tables.len());
        let mut list_entries = Vec::with_capacity(raw.tables.len());
        for (idx, table) in raw.tables.iter().enumerate() {
            if let Some(name) = table["name"].as_str() {
                by_name.insert(name.to_owned(), idx);
            }
            list_entries.push(json!({
                "name": table["name"],
                "model_type": table["model_type"],
                "model_found": table["model_found"],
                "record_count": table["record_count"],
                "field_count": table["fields"].as_array().map_or(0, Vec::len),
            }));
        }
        Self {
            region: raw.region,
            source: raw.source,
            client_version: raw.client_version,
            apk_sha256: raw.apk_sha256,
            base_apk_sha256: raw.base_apk_sha256,
            tables: raw.tables,
            list_entries,
            by_name,
        }
    }
}

fn schema(region: Region) -> &'static SchemaIndex {
    match region {
        Region::Global => GLOBAL_SCHEMA.get_or_init(|| {
            SchemaIndex::from_str(include_str!("../data/master-schema-global.json"))
        }),
        Region::Jp => JP_SCHEMA
            .get_or_init(|| SchemaIndex::from_str(include_str!("../data/master-schema-jp.json"))),
    }
}

pub fn list(region: Region) -> Value {
    let schema = schema(region);
    json!({
        "region": schema.region,
        "source": schema.source,
        "client_version": schema.client_version,
        "apk_sha256": schema.apk_sha256,
        "records_available": false,
        "entries": schema.list_entries,
    })
}

pub fn get(region: Region, name: &str) -> Result<Value, AppError> {
    let schema = schema(region);
    let idx = *schema.by_name.get(name).ok_or(AppError::NotFound)?;
    Ok(json!({
        "region": schema.region,
        "source": schema.source,
        "client_version": schema.client_version,
        "apk_sha256": schema.apk_sha256,
        "records_available": false,
        "table": &schema.tables[idx],
    }))
}

#[derive(Deserialize)]
struct SnapshotSummary<'a> {
    #[serde(borrow)]
    source_apk_sha256: Option<Cow<'a, str>>,
    #[serde(borrow)]
    source_asset_pack_apk_sha256: Option<Cow<'a, str>>,
    #[serde(borrow)]
    source_base_apk_sha256: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct MasterTableFile {
    #[serde(rename = "_allData")]
    all_data: Vec<Value>,
}

#[derive(Deserialize)]
struct MasterTextFile {
    #[serde(rename = "_allData")]
    all_data: Vec<MasterTextRow>,
}

#[derive(Deserialize)]
struct MasterTextRow {
    #[serde(rename = "_id", default)]
    id: Value,
    #[serde(rename = "_japanese", default)]
    japanese: Value,
}

async fn verify_snapshot(
    region: Region,
    directory: &Path,
    schema: &SchemaIndex,
) -> Result<(), AppError> {
    let summary_bytes = tokio::fs::read(directory.join("summary.json"))
        .await
        .map_err(|error| {
            tracing::warn!(?region, ?error, "cannot read offline Master summary.json");
            AppError::MasterDataUnavailable
        })?;
    let summary: SnapshotSummary<'_> = serde_json::from_slice(&summary_bytes).map_err(|error| {
        tracing::warn!(?region, ?error, "invalid offline Master summary.json");
        AppError::MasterDataUnavailable
    })?;
    let expected_hash = match region {
        Region::Global => summary.source_apk_sha256.as_deref(),
        Region::Jp => summary.source_asset_pack_apk_sha256.as_deref(),
    };
    if expected_hash != schema.apk_sha256.as_str()
        || (region == Region::Jp
            && summary.source_base_apk_sha256.as_deref() != schema.base_apk_sha256.as_str())
    {
        tracing::warn!(?region, "offline Master snapshot APK provenance mismatch");
        return Err(AppError::MasterDataUnavailable);
    }
    Ok(())
}

async fn read_table_entries(
    region: Region,
    directory: &Path,
    name: &str,
) -> Result<Value, AppError> {
    let content = tokio::fs::read(directory.join(format!("{name}.json")))
        .await
        .map_err(|error| {
            tracing::warn!(?region, table = name, ?error, "cannot read Master table");
            AppError::MasterDataUnavailable
        })?;
    tokio::task::spawn_blocking(move || {
        let file: MasterTableFile =
            serde_json::from_slice(&content).map_err(|_| AppError::MasterDataUnavailable)?;
        Ok(Value::Array(file.all_data))
    })
    .await
    .map_err(|_| AppError::MasterDataUnavailable)?
}

fn build_records_document(schema: &SchemaIndex, entries: Value) -> Value {
    json!({
        "region": schema.region,
        "source": "apk_master_snapshot",
        "client_version": schema.client_version,
        "apk_sha256": schema.apk_sha256,
        "entries": entries,
    })
}

pub async fn records(region: Region, directory: &Path, name: &str) -> Result<Value, AppError> {
    let schema = schema(region);
    if !schema.by_name.contains_key(name) {
        return Err(AppError::NotFound);
    }
    verify_snapshot(region, directory, schema).await?;
    let entries = read_table_entries(region, directory, name).await?;
    Ok(build_records_document(schema, entries))
}

pub const JP_RESOURCES: &[&str] = &[
    "cards",
    "music",
    "events",
    "characters",
    "bands",
    "gacha",
    "items",
    "stamps",
    "shops",
    "login-bonuses",
    "arena-seasons",
    "arena-leagues",
    "arena-ranks",
];

pub(crate) struct CatalogSpec {
    pub(crate) table: &'static str,
    name_field: Option<&'static str>,
    subtitle_field: Option<&'static str>,
}

impl CatalogSpec {
    pub(crate) fn needs_text(&self, document: &Value) -> bool {
        document["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| self.entry_needs_text(entry)))
    }

    pub(crate) fn entry_needs_text(&self, entry: &Value) -> bool {
        [self.name_field, self.subtitle_field]
            .into_iter()
            .flatten()
            .any(|field| text_key(&entry[field]).is_some())
    }
}

pub(crate) fn catalog_spec(resource: &str) -> Option<CatalogSpec> {
    let (table, name_field, subtitle_field) = match resource {
        "cards" => (
            "MasterMemberCard",
            Some("_nameTextID"),
            Some("_subtitleTextID"),
        ),
        "music" => ("MasterLiveMusic", Some("_titleTextID"), None),
        "events" => ("MasterEvent", Some("_nameTextId"), None),
        "characters" => ("MasterCharacter", Some("_nameTextID"), None),
        "bands" => ("MasterBand", Some("_nameTextID"), None),
        "gacha" => ("MasterGacha", Some("_nameTextId"), None),
        "items" => ("MasterItem", Some("_nameTextId"), None),
        "stamps" => ("MasterStamp", Some("_nameTextId"), None),
        "shops" => ("MasterShop", Some("_nameTextId"), None),
        "login-bonuses" => ("MasterLoginBonus", Some("_nameTextID"), None),
        "arena-seasons" => ("MasterArenaSeason", Some("_nameTextId"), None),
        "arena-leagues" => ("MasterArenaLeague", Some("_nameTextId"), None),
        "arena-ranks" => ("MasterArenaRank", Some("_nameTextId"), None),
        _ => return None,
    };
    Some(CatalogSpec {
        table,
        name_field,
        subtitle_field,
    })
}

async fn read_master_text_bytes(directory: &Path) -> Result<Vec<u8>, AppError> {
    tokio::fs::read(directory.join("MasterText.json"))
        .await
        .map_err(|error| {
            tracing::warn!(
                region = ?Region::Jp,
                table = "MasterText",
                ?error,
                "cannot read Master table"
            );
            AppError::MasterDataUnavailable
        })
}

pub async fn jp_catalog(directory: &Path, resource: &str) -> Result<Value, AppError> {
    let spec = catalog_spec(resource).ok_or(AppError::NotFound)?;
    let schema = schema(Region::Jp);
    verify_snapshot(Region::Jp, directory, schema).await?;
    let mut document = build_records_document(
        schema,
        read_table_entries(Region::Jp, directory, spec.table).await?,
    );
    let text_bytes = if spec.needs_text(&document) {
        Some(read_master_text_bytes(directory).await?)
    } else {
        None
    };
    let resource = resource.to_owned();
    tokio::task::spawn_blocking(move || {
        let entries = document["entries"]
            .as_array_mut()
            .ok_or(AppError::MasterDataUnavailable)?;
        if let Some(bytes) = text_bytes {
            let text_file: MasterTextFile =
                serde_json::from_slice(&bytes).map_err(|_| AppError::MasterDataUnavailable)?;
            let mut texts = HashMap::with_capacity(text_file.all_data.len());
            for row in &text_file.all_data {
                if let (Some(key), Some(ja)) = (text_key(&row.id), row.japanese.as_str()) {
                    texts.insert(key, ja);
                }
            }
            enrich_catalog_entries(entries, &spec, Some(&texts))?;
        } else {
            enrich_catalog_entries(entries, &spec, None)?;
        }
        document["resource"] = json!(resource);
        document["table"] = json!(spec.table);
        Ok(document)
    })
    .await
    .map_err(|_| AppError::MasterDataUnavailable)?
}

pub fn normalize_jp_catalog(
    mut document: Value,
    text_document: Option<&Value>,
    resource: &str,
) -> Result<Value, AppError> {
    let spec = catalog_spec(resource).ok_or(AppError::NotFound)?;
    let entries = document["entries"]
        .as_array_mut()
        .ok_or(AppError::MasterDataUnavailable)?;
    let needs_text = entries.iter().any(|entry| spec.entry_needs_text(entry));

    if needs_text {
        let text_entries = text_document
            .and_then(|doc| doc["entries"].as_array())
            .ok_or(AppError::MasterDataUnavailable)?;
        let mut texts = HashMap::with_capacity(text_entries.len());
        for entry in text_entries {
            if let (Some(key), Some(ja)) = (text_key(&entry["_id"]), entry["_japanese"].as_str()) {
                texts.insert(key, ja);
            }
        }
        enrich_catalog_entries(entries, &spec, Some(&texts))?;
    } else {
        enrich_catalog_entries(entries, &spec, None)?;
    }
    document["resource"] = json!(resource);
    document["table"] = json!(spec.table);
    Ok(document)
}

fn enrich_catalog_entries(
    entries: &mut [Value],
    spec: &CatalogSpec,
    texts: Option<&HashMap<Cow<'_, str>, &str>>,
) -> Result<(), AppError> {
    for entry in entries {
        let object = entry
            .as_object_mut()
            .ok_or(AppError::MasterDataUnavailable)?;
        if let Some(id) = object.get("_id").cloned() {
            object.insert("id".into(), id);
        }
        if let Some(texts) = texts {
            for (field, output) in [
                (spec.name_field, "name_ja"),
                (spec.subtitle_field, "subtitle_ja"),
            ] {
                if let Some(text) = field
                    .and_then(|field| object.get(field))
                    .and_then(text_key)
                    .and_then(|id| texts.get(&id))
                {
                    object.insert(output.into(), Value::String((*text).to_owned()));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn text_key(value: &Value) -> Option<Cow<'_, str>> {
    match value {
        Value::String(key) => Some(Cow::Borrowed(key)),
        Value::Number(key) => Some(Cow::Owned(key.to_string())),
        _ => None,
    }
}

fn int_to_stack_str(mut n: u64, negative: bool, buf: &mut [u8; 24]) -> &str {
    let mut pos = buf.len();
    if n == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while n > 0 {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        if negative {
            pos -= 1;
            buf[pos] = b'-';
        }
    }
    std::str::from_utf8(&buf[pos..]).expect("ascii digits")
}

fn matches_text_key(value: &Value, target: &str) -> bool {
    match value {
        Value::String(key) => key == target,
        Value::Number(key) => {
            let mut buf = [0u8; 24];
            if let Some(i) = key.as_i64() {
                int_to_stack_str(i.unsigned_abs(), i < 0, &mut buf) == target
            } else if let Some(u) = key.as_u64() {
                int_to_stack_str(u, false, &mut buf) == target
            } else {
                key.to_string() == target
            }
        }
        _ => false,
    }
}

fn resolve_entry_texts<'a, I>(
    object: &mut serde_json::Map<String, Value>,
    spec: &CatalogSpec,
    rows: I,
) where
    I: Iterator<Item = (&'a Value, &'a Value)>,
{
    let name_target = spec
        .name_field
        .and_then(|f| object.get(f))
        .and_then(text_key);
    let subtitle_target = spec
        .subtitle_field
        .and_then(|f| object.get(f))
        .and_then(text_key);
    let mut name_ja: Option<&str> = None;
    let mut subtitle_ja: Option<&str> = None;
    if name_target.is_some() || subtitle_target.is_some() {
        for (row_id, row_ja) in rows {
            if name_ja.is_none() {
                if let Some(target) = &name_target {
                    if matches_text_key(row_id, target) {
                        if let Some(ja) = row_ja.as_str() {
                            name_ja = Some(ja);
                        }
                    }
                }
            }
            if subtitle_ja.is_none() {
                if let Some(target) = &subtitle_target {
                    if matches_text_key(row_id, target) {
                        if let Some(ja) = row_ja.as_str() {
                            subtitle_ja = Some(ja);
                        }
                    }
                }
            }
            if (name_target.is_none() || name_ja.is_some())
                && (subtitle_target.is_none() || subtitle_ja.is_some())
            {
                break;
            }
        }
    }
    let name_ja = name_ja.map(str::to_owned);
    let subtitle_ja = subtitle_ja.map(str::to_owned);
    drop(name_target);
    drop(subtitle_target);
    if let Some(text) = name_ja {
        object.insert("name_ja".into(), Value::String(text));
    }
    if let Some(text) = subtitle_ja {
        object.insert("subtitle_ja".into(), Value::String(text));
    }
}

pub(crate) fn parse_master_id(id: &str) -> Result<i64, AppError> {
    id.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or(AppError::InvalidMasterId)
}

pub(crate) fn extract_catalog_entry(document: &mut Value, id: i64) -> Result<Value, AppError> {
    let entries = document
        .as_object_mut()
        .and_then(|map| map.remove("entries"))
        .ok_or(AppError::MasterDataUnavailable)?;
    let Value::Array(entries) = entries else {
        return Err(AppError::MasterDataUnavailable);
    };
    entries
        .into_iter()
        .find(|entry| {
            entry["_id"].as_i64() == Some(id)
                || entry["_id"].as_str().and_then(|v| v.parse::<i64>().ok()) == Some(id)
        })
        .ok_or(AppError::NotFound)
}

pub(crate) fn normalize_jp_catalog_entry(
    mut document: Value,
    mut entry: Value,
    text_document: Option<&Value>,
    resource: &str,
) -> Result<Value, AppError> {
    let spec = catalog_spec(resource).ok_or(AppError::NotFound)?;
    let needs_text = spec.entry_needs_text(&entry);
    let object = entry
        .as_object_mut()
        .ok_or(AppError::MasterDataUnavailable)?;
    if let Some(id) = object.get("_id").cloned() {
        object.insert("id".into(), id);
    }
    if needs_text {
        let entries = text_document
            .and_then(|doc| doc["entries"].as_array())
            .ok_or(AppError::MasterDataUnavailable)?;
        resolve_entry_texts(
            object,
            &spec,
            entries.iter().map(|row| (&row["_id"], &row["_japanese"])),
        );
    }
    document["resource"] = json!(resource);
    document["table"] = json!(spec.table);
    document["entry"] = entry;
    Ok(document)
}

pub async fn jp_catalog_entry(
    directory: &Path,
    resource: &str,
    id: &str,
) -> Result<Value, AppError> {
    let id = parse_master_id(id)?;
    let spec = catalog_spec(resource).ok_or(AppError::NotFound)?;
    let schema = schema(Region::Jp);
    verify_snapshot(Region::Jp, directory, schema).await?;
    let mut document = build_records_document(
        schema,
        read_table_entries(Region::Jp, directory, spec.table).await?,
    );
    let mut entry = extract_catalog_entry(&mut document, id)?;
    if spec.entry_needs_text(&entry) {
        let bytes = read_master_text_bytes(directory).await?;
        let resource = resource.to_owned();
        return tokio::task::spawn_blocking(move || {
            let text_file: MasterTextFile =
                serde_json::from_slice(&bytes).map_err(|_| AppError::MasterDataUnavailable)?;
            let object = entry
                .as_object_mut()
                .ok_or(AppError::MasterDataUnavailable)?;
            if let Some(id_val) = object.get("_id").cloned() {
                object.insert("id".into(), id_val);
            }
            resolve_entry_texts(
                object,
                &spec,
                text_file
                    .all_data
                    .iter()
                    .map(|row| (&row.id, &row.japanese)),
            );
            document["resource"] = json!(resource);
            document["table"] = json!(spec.table);
            document["entry"] = entry;
            Ok(document)
        })
        .await
        .map_err(|_| AppError::MasterDataUnavailable)?;
    }
    normalize_jp_catalog_entry(document, entry, None, resource)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_text_ids_preserve_string_and_numeric_matches() {
        let document = json!({"entries":[
            {"_id":1,"_nameTextID":"name","_subtitleTextID":42},
            {"_id":2,"_nameTextID":"missing"}
        ]});
        let texts = json!({"entries":[
            {"_id":"name","_japanese":"名前"},
            {"_id":42,"_japanese":"副題"}
        ]});
        let result = normalize_jp_catalog(document, Some(&texts), "cards").unwrap();
        assert_eq!(result["entries"][0]["id"], 1);
        assert_eq!(result["entries"][0]["name_ja"], "名前");
        assert_eq!(result["entries"][0]["subtitle_ja"], "副題");
        assert!(result["entries"][1].get("name_ja").is_none());

        let single = normalize_jp_catalog_entry(
            json!({"entries": []}),
            json!({"_id":1,"_nameTextID":"name","_subtitleTextID":"42"}),
            Some(&texts),
            "cards",
        )
        .unwrap();
        assert_eq!(single["entry"]["id"], 1);
        assert_eq!(single["entry"]["name_ja"], "名前");
        assert_eq!(single["entry"]["subtitle_ja"], "副題");

        assert!(matches_text_key(&json!(i64::MIN), &i64::MIN.to_string()));
        assert!(!matches_text_key(&json!(42), "+42"));
        assert!(!matches_text_key(&json!(42), "042"));
    }
}
