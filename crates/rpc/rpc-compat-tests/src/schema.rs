//! Loads `OpenRPC` result schemas directly from the selected fixture checkout.

use eyre::{eyre, Context, Result};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, path::Path};
use walkdir::WalkDir;

#[derive(Debug)]
pub(crate) struct SchemaCatalog {
    components: Value,
    methods: BTreeMap<String, jsonschema::Validator>,
}

impl SchemaCatalog {
    #[cfg(test)]
    pub(crate) const fn for_test(
        components: Value,
        methods: BTreeMap<String, jsonschema::Validator>,
    ) -> Self {
        Self { components, methods }
    }

    pub(crate) fn load(root: &Path) -> Result<Self> {
        let mut components = Map::new();
        for directory in ["src/schemas", "src/engine/openrpc/schemas"] {
            for document in documents(&root.join(directory))? {
                let schemas =
                    document.as_object().ok_or_else(|| eyre!("expected a schema object"))?;
                for (name, schema) in schemas {
                    if components.insert(name.clone(), schema.clone()).is_some() {
                        return Err(eyre!("duplicate OpenRPC component {name}"))
                    }
                }
            }
        }
        let components = Value::Object(components);
        let mut methods = BTreeMap::new();
        for directory in
            ["src/eth", "src/debug", "src/txpool", "src/testing", "src/engine/openrpc/methods"]
        {
            for document in documents(&root.join(directory))? {
                for method in document.as_array().ok_or_else(|| eyre!("expected a method array"))? {
                    if let (Some(name), Some(schema)) =
                        (method["name"].as_str(), method.pointer("/result/schema"))
                    {
                        let validator = compile(&components, schema)
                            .wrap_err_with(|| format!("invalid result schema for {name}"))?;
                        if methods.insert(name.to_owned(), validator).is_some() {
                            return Err(eyre!("duplicate OpenRPC method {name}"))
                        }
                    }
                }
            }
        }
        if methods.is_empty() {
            return Err(eyre!(
                "no OpenRPC methods below {}; provide a full fixture checkout",
                root.display()
            ))
        }
        Ok(Self { components, methods })
    }

    pub(crate) fn validate(&self, method: &str, value: &Value) -> Result<()> {
        let validator = self
            .methods
            .get(method)
            .ok_or_else(|| eyre!("no OpenRPC result schema for {method}"))?;
        validate(validator, value)
    }

    pub(crate) fn reference(&self, reference: &str) -> Result<jsonschema::Validator> {
        let pointer = reference
            .strip_prefix("#/components/schemas/")
            .ok_or_else(|| eyre!("unsupported OpenRPC reference {reference:?}"))?;
        if self.components.pointer(&format!("/{pointer}")).is_none() {
            return Err(eyre!("unknown OpenRPC reference {reference:?}"))
        }
        compile(&self.components, &json!({"$ref": reference}))
    }
}

fn compile(components: &Value, schema: &Value) -> Result<jsonschema::Validator> {
    let mut options = jsonschema::options();
    for component in components.as_object().into_iter().flat_map(|object| object.values()) {
        if let Some(id) = component.get("$id").and_then(Value::as_str) {
            let mut component = component.clone();
            if let Some(object) = component.as_object_mut() {
                object.remove("$id");
            }
            // Component IDs identify local schemas, not documents to fetch over HTTP.
            let resource = json!({
                "$schema": "https://json-schema.org/draft/2019-09/schema",
                "components": {"schemas": components},
                "allOf": [component],
            });
            options = options.with_resource(id, jsonschema::Resource::from_contents(resource));
        }
    }
    // allOf preserves both object and boolean result schemas.
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2019-09/schema",
        "components": {"schemas": components},
        "allOf": [schema],
    });
    options.build(&schema).map_err(|error| eyre!("{error}"))
}

pub(crate) fn validate(validator: &jsonschema::Validator, value: &Value) -> Result<()> {
    validator.validate(value).map_err(|error| eyre!("{} at {}", error, error.instance_path()))
}

fn documents(directory: &Path) -> Result<Vec<Value>> {
    if !directory.is_dir() {
        return Ok(Vec::new())
    }
    let mut paths = Vec::new();
    for entry in WalkDir::new(directory).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_file() &&
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "yaml" || ext == "yml" || ext == "json")
        {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            yaml_serde::from_str(&reth_fs_util::read_to_string(&path)?)
                .wrap_err_with(|| format!("invalid schema source {}", path.display()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_component_refs_and_boolean_schemas() {
        let components = json!({"quantity": {"type":"string", "pattern":"^0x[0-9a-f]+$"}});
        let validator =
            compile(&components, &json!({"$ref":"#/components/schemas/quantity"})).unwrap();
        assert!(validator.is_valid(&json!("0x1")));
        assert!(!validator.is_valid(&json!(1)));
        assert!(compile(&components, &json!(true)).unwrap().is_valid(&json!(null)));
        assert!(!compile(&components, &json!(false)).unwrap().is_valid(&json!(null)));
    }

    #[test]
    fn resolves_recursive_component_ids_without_network_access() {
        let components = json!({
            "quantity": {"type":"string", "pattern":"^0x[0-9a-f]+$"},
            "Frame": {
                "$id":"https://example.com/frame",
                "type":"object", "required":["gas"],
                "properties": {
                    "gas":{"$ref":"#/components/schemas/quantity"},
                    "calls":{"type":"array", "items":{"$ref":"https://example.com/frame"}}
                }
            }
        });
        let validator =
            compile(&components, &json!({"$ref":"#/components/schemas/Frame"})).unwrap();
        assert!(validator.is_valid(&json!({"gas":"0x1", "calls":[{"gas":"0x2"}]})));
        assert!(!validator.is_valid(&json!({"gas":"0x1", "calls":[{"gas":2}]})));
    }
}
