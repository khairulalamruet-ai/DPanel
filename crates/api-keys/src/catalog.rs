//! The tools: every operation of the panel's API that a key may be given, read from the API
//! description (`openapi.json`). A tool is named by its operation id; its category is the
//! operation's tag; its input is the operation's path and query parameters and its body.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value, json};

/// Who may be given a tool: the API's areas follow the account kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    /// `/api/v1/admin/...`: administrators.
    Admin,
    /// `/api/v1/reseller/...`: resellers.
    Reseller,
    /// `/api/v1/client/...`: hosting customers.
    Client,
    /// Everything else a signed-in account uses.
    Shared,
}

/// One tool.
#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    /// The operation id (the tool's name).
    pub name: String,
    /// HTTP method, upper case.
    pub method: String,
    /// Path template (`/api/v1/admin/users/{id}`).
    pub path: String,
    /// The operation's first tag.
    pub category: String,
    /// What it does.
    pub description: String,
    /// Who may be given it.
    pub area: Area,
    /// Whether it changes something (any method but GET).
    pub changes: bool,
    /// The JSON Schema of its arguments.
    #[serde(skip)]
    pub input_schema: Value,
    /// Path parameter names, in order.
    #[serde(skip)]
    pub path_params: Vec<String>,
    /// Query parameter names.
    #[serde(skip)]
    pub query_params: Vec<String>,
    /// Whether it takes a JSON body.
    #[serde(skip)]
    pub has_body: bool,
}

/// Paths no key may reach: signing in and out, sessions, second factors and passwords, the
/// public routes, and the keys themselves.
fn excluded(path: &str) -> bool {
    path.starts_with("/api/v1/public/")
        || path.starts_with("/api/v1/auth/")
        || path.starts_with("/api/v1/account/api-")
        || path.starts_with("/api/v1/admin/api-keys")
        || path == "/api/v1/mcp"
}

fn area_of(path: &str) -> Area {
    if path.starts_with("/api/v1/admin/") {
        Area::Admin
    } else if path.starts_with("/api/v1/reseller/") {
        Area::Reseller
    } else if path.starts_with("/api/v1/client/") {
        Area::Client
    } else {
        Area::Shared
    }
}

/// Every tool, and a matcher from a request to its tool.
#[derive(Debug, Default)]
pub struct Catalog {
    tools: Vec<Tool>,
    by_name: BTreeMap<String, usize>,
}

impl Catalog {
    /// Reads the tools from the API description.
    #[must_use]
    pub fn from_openapi(doc: &Value) -> Self {
        let components = doc
            .pointer("/components/schemas")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut tools = Vec::new();
        let Some(paths) = doc.get("paths").and_then(Value::as_object) else {
            return Self::default();
        };
        for (path, item) in paths {
            if excluded(path) {
                continue;
            }
            let Some(item) = item.as_object() else {
                continue;
            };
            for (method, op) in item {
                if !matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                    continue;
                }
                let Some(name) = op.get("operationId").and_then(Value::as_str) else {
                    continue;
                };
                tools.push(tool(path, method, name, op, &components));
            }
        }
        tools.sort_by(|a, b| (&a.category, &a.name).cmp(&(&b.category, &b.name)));
        let by_name = tools
            .iter()
            .enumerate()
            .map(|(i, t)| (t.name.clone(), i))
            .collect();
        Self { tools, by_name }
    }

    /// Every tool, by category then name.
    #[must_use]
    pub fn all(&self) -> &[Tool] {
        &self.tools
    }

    /// The tool of that name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.by_name.get(name).map(|i| &self.tools[*i])
    }

    /// The tool a request reaches: the template that fits the path, the one with the most
    /// fixed parts when several do (`/users/me` before `/users/{id}`).
    #[must_use]
    pub fn find(&self, method: &str, path: &str) -> Option<&Tool> {
        let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
        self.tools
            .iter()
            .filter(|t| t.method.eq_ignore_ascii_case(method))
            .filter_map(|t| {
                let tpl: Vec<&str> = t.path.split('/').collect();
                if tpl.len() != parts.len() {
                    return None;
                }
                let mut fixed = 0usize;
                for (a, b) in tpl.iter().zip(&parts) {
                    if a.starts_with('{') && a.ends_with('}') {
                        if b.is_empty() {
                            return None;
                        }
                    } else if a == b {
                        fixed += 1;
                    } else {
                        return None;
                    }
                }
                Some((fixed, t))
            })
            .max_by_key(|(fixed, _)| *fixed)
            .map(|(_, t)| t)
    }

    /// Whether every name is a tool the area may have.
    #[must_use]
    pub fn unknown<'a>(&self, names: &'a [String], areas: &[Area]) -> Vec<&'a str> {
        names
            .iter()
            .filter(|n| self.get(n).is_none_or(|t| !areas.contains(&t.area)))
            .map(String::as_str)
            .collect()
    }
}

fn tool(path: &str, method: &str, name: &str, op: &Value, components: &Map<String, Value>) -> Tool {
    let text = |k: &str| op.get(k).and_then(Value::as_str).unwrap_or_default().trim();
    let summary = text("summary");
    let description = match (summary, text("description")) {
        ("", d) => d.to_owned(),
        (s, "") => s.to_owned(),
        (s, d) if d.starts_with(s) => d.to_owned(),
        (s, d) => format!("{s}. {d}"),
    };
    let mut properties = Map::new();
    let mut required = Vec::new();
    let mut path_params = Vec::new();
    let mut query_params = Vec::new();
    for p in op
        .get("parameters")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (Some(pname), Some(place)) = (
            p.get("name").and_then(Value::as_str),
            p.get("in").and_then(Value::as_str),
        ) else {
            continue;
        };
        let mut schema = p
            .get("schema")
            .map(|s| resolve(s, components, &mut BTreeSet::new(), 0))
            .unwrap_or_else(|| json!({}));
        if let (Some(d), Some(obj)) = (p.get("description"), schema.as_object_mut()) {
            obj.insert("description".into(), d.clone());
        }
        match place {
            "path" => path_params.push(pname.to_owned()),
            "query" => query_params.push(pname.to_owned()),
            _ => continue,
        }
        if place == "path" || p.get("required").and_then(Value::as_bool) == Some(true) {
            required.push(Value::from(pname));
        }
        properties.insert(pname.to_owned(), schema);
    }
    let body = op.pointer("/requestBody/content/application~1json/schema");
    if let Some(b) = body {
        properties.insert(
            "body".into(),
            resolve(b, components, &mut BTreeSet::new(), 0),
        );
        if op.pointer("/requestBody/required").and_then(Value::as_bool) == Some(true) {
            required.push("body".into());
        }
    }
    let tag = op
        .pointer("/tags/0")
        .and_then(Value::as_str)
        .unwrap_or("other")
        .to_owned();
    Tool {
        name: name.to_owned(),
        method: method.to_ascii_uppercase(),
        path: path.to_owned(),
        category: tag,
        description: if description.is_empty() {
            format!("{} {path}", method.to_ascii_uppercase())
        } else {
            description
        },
        area: area_of(path),
        changes: method != "get",
        input_schema: json!({ "type": "object", "properties": properties, "required": required }),
        path_params,
        query_params,
        has_body: body.is_some(),
    }
}

/// A schema with its `$ref`s written out (a cycle or a deep nesting becomes a plain object).
fn resolve(
    s: &Value,
    components: &Map<String, Value>,
    seen: &mut BTreeSet<String>,
    depth: usize,
) -> Value {
    if depth > 8 {
        return json!({ "type": "object" });
    }
    match s {
        Value::Object(o) => {
            if let Some(r) = o.get("$ref").and_then(Value::as_str) {
                let name = r.rsplit('/').next().unwrap_or_default().to_owned();
                let Some(target) = components.get(&name) else {
                    return json!({ "type": "object" });
                };
                if !seen.insert(name.clone()) {
                    return json!({ "type": "object", "description": name });
                }
                let out = resolve(target, components, seen, depth + 1);
                seen.remove(&name);
                return out;
            }
            Value::Object(
                o.iter()
                    .filter(|(k, _)| k.as_str() != "example" && k.as_str() != "examples")
                    .map(|(k, v)| (k.clone(), resolve(v, components, seen, depth + 1)))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| resolve(v, components, seen, depth + 1))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn doc() -> Value {
        json!({
            "paths": {
                "/api/v1/admin/users": {
                    "get": { "operationId": "listUsers", "tags": ["users"], "summary": "List users",
                             "parameters": [{ "name": "q", "in": "query", "schema": { "type": "string" } }] },
                    "post": { "operationId": "createUser", "tags": ["users"],
                              "requestBody": { "required": true, "content": { "application/json": { "schema": { "$ref": "#/components/schemas/NewUser" } } } } }
                },
                "/api/v1/admin/users/{id}": {
                    "delete": { "operationId": "deleteUser", "tags": ["users"],
                                "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }] }
                },
                "/api/v1/admin/users/me": { "delete": { "operationId": "deleteMe", "tags": ["users"] } },
                "/api/v1/client/sites": { "get": { "operationId": "listSites", "tags": ["sites"] } },
                "/api/v1/auth/me": { "get": { "operationId": "me", "tags": ["auth"] } }
            },
            "components": { "schemas": { "NewUser": { "type": "object", "properties": { "name": { "type": "string" }, "parent": { "$ref": "#/components/schemas/NewUser" } } } } }
        })
    }

    #[test]
    fn the_api_description_becomes_tools() {
        let c = Catalog::from_openapi(&doc());
        assert_eq!(c.all().len(), 5);
        assert!(c.get("me").is_none());
        let create = c.get("createUser").unwrap();
        assert!(create.changes && create.has_body);
        assert_eq!(create.area, Area::Admin);
        assert_eq!(
            create
                .input_schema
                .pointer("/properties/body/properties/name/type"),
            Some(&json!("string"))
        );
        // A schema that names itself stops instead of going on forever.
        assert_eq!(
            create
                .input_schema
                .pointer("/properties/body/properties/parent/type"),
            Some(&json!("object"))
        );
        assert_eq!(c.get("listSites").unwrap().area, Area::Client);
        assert_eq!(c.get("deleteUser").unwrap().path_params, vec!["id"]);
    }

    #[test]
    fn requests_find_their_tool() {
        let c = Catalog::from_openapi(&doc());
        let name = |m: &str, p: &str| c.find(m, p).map(|t| t.name.clone());
        assert_eq!(
            name("GET", "/api/v1/admin/users").as_deref(),
            Some("listUsers")
        );
        assert_eq!(
            name("DELETE", "/api/v1/admin/users/42").as_deref(),
            Some("deleteUser")
        );
        assert_eq!(
            name("DELETE", "/api/v1/admin/users/me").as_deref(),
            Some("deleteMe")
        );
        assert_eq!(name("PUT", "/api/v1/admin/users"), None);
        assert_eq!(name("GET", "/api/v1/auth/me"), None);
        assert_eq!(name("DELETE", "/api/v1/admin/users/"), None);
        assert_eq!(
            c.unknown(
                &["listUsers".into(), "listSites".into(), "nope".into()],
                &[Area::Admin, Area::Shared]
            ),
            vec!["listSites", "nope"]
        );
    }
}
