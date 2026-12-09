use serde_json::{json, Value};

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn matches_text_key(value: &Value, target: &str) -> bool {
    match value {
        Value::String(key) => key == target,
        Value::Number(key) => {
            use std::io::Write;
            let mut buf = [0u8; 32];
            let mut cursor = std::io::Cursor::new(&mut buf[..]);
            if write!(cursor, "{key}").is_ok() {
                let len = cursor.position() as usize;
                buf[..len] == *target.as_bytes()
            } else {
                key.to_string() == target
            }
        }
        _ => false,
    }
}

fn resolve_card_texts<'a>(
    rows: &'a [Value],
    name_id: Option<&str>,
    subtitle_id: Option<&str>,
) -> (Option<&'a str>, Option<&'a str>) {
    if name_id.is_none() && subtitle_id.is_none() {
        return (None, None);
    }
    let mut name = None;
    let mut subtitle = None;
    let mut found_name = name_id.is_none();
    let mut found_subtitle = subtitle_id.is_none();
    for row in rows {
        let row_id = &row["_id"];
        if !found_name && name_id.is_some_and(|id| matches_text_key(row_id, id)) {
            name = row["_japanese"].as_str().filter(|v| !v.is_empty());
            found_name = true;
        }
        if !found_subtitle && subtitle_id.is_some_and(|id| matches_text_key(row_id, id)) {
            subtitle = row["_japanese"].as_str().filter(|v| !v.is_empty());
            found_subtitle = true;
        }
        if found_name && found_subtitle {
            break;
        }
    }
    (name, subtitle)
}

pub(super) fn summarize(
    raw: &Value,
    ranks: Option<&[Value]>,
    cards: Option<&[Value]>,
    texts: Option<&[Value]>,
    version: Option<&str>,
) -> Value {
    let profile = &raw["playerProfile"];
    let exp = integer(&profile["rankExp"]).filter(|exp| *exp >= 0);
    let level = exp.and_then(|exp| {
        ranks?
            .iter()
            .filter_map(|row| Some((integer(&row["_exp"])?, integer(&row["_rank"])?)))
            .filter(|(threshold, rank)| *threshold >= 0 && *rank > 0 && exp >= *threshold)
            .max_by_key(|(threshold, _)| *threshold)
            .map(|(_, rank)| rank)
    });
    let master_id = integer(&profile["favoriteMemberCardMasterId"]).filter(|id| *id > 0);
    let card = master_id.and_then(|id| cards?.iter().find(|row| integer(&row["_id"]) == Some(id)));
    let (name, subtitle) = match (card, texts) {
        (Some(card), Some(rows)) => resolve_card_texts(
            rows,
            crate::offline_master::text_key(&card["_nameTextID"]).as_deref(),
            crate::offline_master::text_key(&card["_subtitleTextID"]).as_deref(),
        ),
        _ => (None, None),
    };
    let updated = integer(&profile["lastUpdatedAt"])
        .filter(|stamp| *stamp > 0)
        .and_then(|stamp| chrono::DateTime::from_timestamp(stamp, 0));
    json!({"player_id":profile["id"], "profile_id":profile["profileId"], "name":profile["name"],
        "player_level":level, "rank_exp":exp,
        "last_updated_at":updated.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        "favorite_member_card":{"master_id":master_id,"name":name,"subtitle":subtitle},
        "master_version":version, "master_status":if ranks.is_some() && cards.is_some() && texts.is_some() {"ready"} else if ranks.is_some() || cards.is_some() || texts.is_some() {"partial"} else {"unavailable"}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_summary_resolves_thresholds_and_handles_unavailable_data() {
        let raw = json!({"playerProfile":{"rankExp":532500,"lastUpdatedAt":"1790473348","favoriteMemberCardMasterId":"48"}});
        let ranks = vec![
            json!({"_rank":25,"_exp":600000}),
            json!({"_rank":24,"_exp":509000}),
            json!({"_rank":1,"_exp":0}),
        ];
        let cards = vec![json!({"_id":48,"_nameTextID":"name","_subtitleTextID":"subtitle"})];
        let texts = vec![
            json!({"_id":"name","_japanese":"矢倉 蓬咲"}),
            json!({"_id":"subtitle","_japanese":"ほんの少しの勇気を鳴らして"}),
        ];
        let summary = summarize(&raw, Some(&ranks), Some(&cards), Some(&texts), Some("v"));
        assert_eq!(summary["player_level"], 24);
        assert_eq!(summary["last_updated_at"], "2026-09-27T01:42:28Z");
        assert_eq!(summary["favorite_member_card"]["name"], "矢倉 蓬咲");
        let absent = summarize(&raw, None, None, None, None);
        assert!(absent["player_level"].is_null());
        assert_eq!(absent["master_status"], "unavailable");
        assert_eq!(absent["last_updated_at"], summary["last_updated_at"]);
        let invalid = summarize(
            &json!({"playerProfile":{"rankExp":-1,"lastUpdatedAt":"bad"}}),
            Some(&ranks),
            Some(&cards),
            Some(&texts),
            Some("v"),
        );
        assert!(invalid["player_level"].is_null());
        assert!(invalid["last_updated_at"].is_null());
        assert!(invalid["favorite_member_card"]["name"].is_null());

        let numeric_same = summarize(
            &json!({"playerProfile":{"favoriteMemberCardMasterId":99}}),
            Some(&ranks),
            Some(&[json!({"_id":99,"_nameTextID":"100","_subtitleTextID":100})]),
            Some(&[json!({"_id":100,"_japanese":"共通"})]),
            Some("v"),
        );
        assert_eq!(numeric_same["favorite_member_card"]["name"], "共通");
        assert_eq!(numeric_same["favorite_member_card"]["subtitle"], "共通");
    }
}
