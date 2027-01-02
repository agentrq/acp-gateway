//! The models and modes an agent offers, as its new session tells of them.

use serde_json::{Value, json};

use crate::agent::text;

/// A model that can be chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// What `--model` takes.
    pub id: String,
    /// What people call it.
    pub name: String,
    /// What the agent says of it.
    pub description: String,
    /// Whether the session starts with it.
    pub current: bool,
    /// Whose it is, or what it is listed under.
    pub group: String,
}

/// Every model in a session's `configOptions`.
pub fn models(options: &Value) -> Vec<Model> {
    let options = options.as_array().map(Vec::as_slice).unwrap_or_default();
    let choices = |option: &&Value| {
        option["type"] == "select"
            && option["options"]
                .as_array()
                .is_some_and(|all| !all.is_empty())
    };
    let certain = |option: &&Value| option["category"] == "model" || option["id"] == "model";
    let mut lists = options.iter().filter(choices);
    let Some(option) = lists
        .clone()
        .find(certain)
        .or_else(|| lists.find(|option| is_about_models(option)))
    else {
        return Vec::new();
    };
    let current = &option["currentValue"];
    let model = |item: &Value, group: &str| {
        let value = item.get("value")?;
        let id = text(value);
        Some(Model {
            name: first(&[text(&item["name"]), id.clone()]),
            description: text(&item["description"]),
            current: !current.is_null() && text(current) == id,
            group: group.to_owned(),
            id,
        })
    };
    let mut models = Vec::new();
    for item in option["options"].as_array().into_iter().flatten() {
        match item["options"]
            .as_array()
            .filter(|_| item.get("group").is_some())
        {
            Some(grouped) => {
                let group = first(&[text(&item["name"]), text(&item["group"])]);
                models.extend(grouped.iter().filter_map(|item| model(item, &group)));
            }
            None => models.extend(model(item, "")),
        }
    }
    models
}

/// The first of `texts` that says something.
fn first(texts: &[String]) -> String {
    texts
        .iter()
        .find(|text| !text.is_empty())
        .cloned()
        .unwrap_or_default()
}

/// Whether an option that does not say so chooses the model. How hard a model
/// thinks is an option beside it, and may have "model" in its name.
fn is_about_models(option: &Value) -> bool {
    let [id, name] = ["id", "name"].map(|field| text(&option[field]).to_lowercase());
    let either = |word: &str| id.contains(word) || name.contains(word);
    !matches!(
        option["category"].as_str(),
        Some("model_config" | "thought_level")
    ) && !["effort", "thinking", "reasoning"].into_iter().any(either)
        && (id == "llm" || either("model"))
}

/// The models for a program: what it can pass back, without the groups people
/// read the table by.
pub fn listing(models: &[Model]) -> Value {
    let all = models.iter().map(|model| {
        json!({
            "id": model.id,
            "name": model.name,
            "description": model.description,
            "current": model.current,
        })
    });
    all.collect()
}

/// The models for a person.
pub fn table(models: &[Model], agent: &str) -> String {
    let rows: Vec<[String; 3]> = models
        .iter()
        .map(|model| {
            let name = Some(&*model.name).filter(|name| *name != model.id);
            let group = (!model.group.is_empty()).then(|| format!("[{}]", model.group));
            let shown: Vec<&str> = group.as_deref().into_iter().chain(name).collect();
            [
                marked(&model.id, model.current),
                shown.join(" "),
                described(&model.description),
            ]
        })
        .collect();
    let width = |column: usize| {
        let widths = rows.iter().map(|row| row[column].chars().count());
        widths.max().unwrap_or(0)
    };
    let (ids, names) = (width(0), width(1));
    let mut table = format!("Models supported by \"{agent}\":\n");
    for [id, name, description] in &rows {
        let gap = if names > 0 { "  " } else { "" };
        let row = format!("  {id:<ids$}{gap}{name:<names$}  {description}");
        table = format!("{table}\n{}", row.trim_end());
    }
    table
}

fn marked(id: &str, current: bool) -> String {
    if current {
        format!("* {id} (current)")
    } else {
        format!("  {id}")
    }
}

fn described(description: &str) -> String {
    if description.is_empty() {
        return String::new();
    }
    format!("— {description}")
}

/// The modes of a new session for a program: every one, and the one it starts
/// in. Nothing when it has none.
pub fn modes(session: &Value) -> Option<(Value, Value)> {
    let modes = &session["modes"];
    let all = modes["availableModes"].as_array()?;
    let listed = all.iter().map(|mode| {
        let mut listed = json!({ "id": mode["id"], "name": mode["name"] });
        if !text(&mode["description"]).is_empty() {
            listed["description"] = mode["description"].clone();
        }
        listed
    });
    (!all.is_empty()).then(|| (listed.collect(), modes["currentModeId"].clone()))
}

/// The same for a person.
pub fn modes_table(modes: &Value, current: &Value) -> String {
    let rows = modes.as_array().into_iter().flatten().map(|mode| {
        let id = marked(&text(&mode["id"]), mode["id"] == *current);
        let description = described(&text(&mode["description"]));
        format!("  {id} {description}").trim_end().to_owned()
    });
    let rows: Vec<String> = rows.collect();
    format!("Modes:\n\n{}", rows.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ids of the models in these options, the current one with a star.
    fn ids(options: &Value) -> String {
        let mark = |model: &Model| if model.current { "*" } else { "" };
        let ids = models(options)
            .into_iter()
            .map(|m| format!("{}{}", m.id, mark(&m)));
        ids.collect::<Vec<_>>().join(",")
    }

    fn option(fields: &Value) -> Value {
        let mut option = json!({ "type": "select", "options": [{ "value": "m" }] });
        let fields = fields.as_object().unwrap().clone();
        option.as_object_mut().unwrap().extend(fields);
        option
    }

    #[test]
    fn the_option_that_chooses_the_model_is_found() {
        for (fields, found) in [
            (json!({ "category": "model" }), true),
            (json!({ "id": "model" }), true),
            (json!({ "id": "llm" }), true),
            (json!({ "name": "Select Model" }), true),
            (json!({ "id": "my_model_id" }), true),
            (json!({ "id": "theme" }), false),
            (json!({ "id": "model_effort" }), false),
            (json!({ "id": "a", "name": "Model reasoning" }), false),
            (json!({ "id": "model-thinking" }), false),
            (
                json!({ "id": "a_model", "category": "model_config" }),
                false,
            ),
            (
                json!({ "id": "a_model", "category": "thought_level" }),
                false,
            ),
            (json!({ "id": "model", "type": "boolean" }), false),
            (json!({ "id": "model", "options": [] }), false),
            (json!({ "id": "model", "options": "all" }), false),
        ] {
            let options = json!([option(&fields)]);
            assert_eq!(ids(&options), if found { "m" } else { "" }, "{fields}");
        }
        assert_eq!(ids(&Value::Null), "");
        // One that says so goes before one that only sounds like it.
        let sure = option(&json!({ "category": "model", "options": [{ "value": "sure" }] }));
        assert_eq!(
            ids(&json!([option(&json!({ "id": "model_x" })), sure])),
            "sure"
        );
    }

    #[test]
    fn odd_entries_are_passed_over() {
        let options = json!([option(
            &json!({ "id": "model", "currentValue": 2, "options": [
            null, "text", { "name": "no value" }, { "value": 2 }, { "value": "a", "name": "" },
            { "group": "g", "options": [{ "value": "b" }, {}] }, { "options": [], "value": "c" },
        ] })
        )]);
        assert_eq!(ids(&options), "2*,a,b,c");
        let all = models(&options);
        assert_eq!((&*all[1].name, &*all[2].group), ("a", "g"));
    }

    #[test]
    fn a_table_lines_up() {
        let model = |id: &str, name: &str, description: &str| Model {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            current: id == "é",
            group: String::new(),
        };
        let bare = [model("é", "é", ""), model("long-one", "long-one", "why")];
        assert_eq!(
            table(&bare, "x"),
            "Models supported by \"x\":\n\n  * é (current)\n    long-one     — why"
        );
        let named = [model("a", "Alpha", "first"), model("b", "b", "second")];
        assert_eq!(
            table(&named, "x"),
            "Models supported by \"x\":\n\n    a  Alpha  — first\n    b         — second"
        );
    }

    #[test]
    fn no_modes_is_nothing() {
        for session in [json!({}), json!({ "modes": { "availableModes": [] } })] {
            assert_eq!(modes(&session), None);
        }
    }
}
