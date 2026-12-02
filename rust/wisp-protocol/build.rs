use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use quote::{format_ident, quote};
use schemars::schema::RootSchema;
use syn::spanned::Spanned;
use syn::{Attribute, Fields, Item, Meta, Token, punctuated::Punctuated};
use typify::{TypeSpace, TypeSpaceSettings};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let schema_dir = manifest_dir.join("../../schemas/live-rpc");

    println!("cargo:rerun-if-changed=build.rs");

    generate_handshake_request(&schema_dir, &out_dir);
    generate_tagged_schema(
        &schema_dir.join("server-handshake.schema.json"),
        &out_dir.join("handshake_response.rs"),
        "RpcHandshakeResponse",
        false,
        false,
    );
    generate_tagged_schema(
        &schema_dir.join("rust-commands.schema.json"),
        &out_dir.join("commands.rs"),
        "WispTypedClientRpcCommands",
        false,
        false,
    );
    generate_tagged_schema(
        &schema_dir.join("rust-events.schema.json"),
        &out_dir.join("events.rs"),
        "WispCurrentLiveEventOutput",
        true,
        true,
    );
}

fn generate_handshake_request(schema_dir: &Path, out_dir: &Path) {
    let schema_path = schema_dir.join("client-handshake.schema.json");
    println!("cargo:rerun-if-changed={}", schema_path.display());

    let raw = fs::read_to_string(&schema_path).expect("read client-handshake schema");
    let value: serde_json::Value =
        serde_json::from_str(&raw).expect("parse client-handshake schema json");
    let constraints = collect_optional_field_constraints(&value, Some("RpcHandshakeRequest"));
    let root: RootSchema = serde_json::from_value(value).expect("parse client-handshake schema");
    let mut type_space = TypeSpace::new(&TypeSpaceSettings::default());
    type_space
        .add_root_schema(root)
        .expect("generate handshake_request types");

    let tokens = quote! { #type_space };
    let mut file: syn::File = syn::parse2(tokens).expect("parse handshake_request AST");
    enforce_optional_field_constraints(&mut file, &constraints);
    wrap_untagged_enum_variants(&mut file, None);

    let rendered = quote! { #file };
    fs::write(out_dir.join("handshake_request.rs"), rendered.to_string())
        .expect("write handshake_request.rs");
}

fn generate_tagged_schema(
    schema_path: &Path,
    out_path: &Path,
    enum_name: &str,
    relax_event_defaults: bool,
    emit_event_type_str: bool,
) {
    println!("cargo:rerun-if-changed={}", schema_path.display());

    let raw = fs::read_to_string(schema_path).expect("read schema file");
    let mut value: serde_json::Value = serde_json::from_str(&raw).expect("parse schema json");

    let mapping = extract_discriminator_mapping(&value);
    let constraints = collect_optional_field_constraints(&value, None);
    let originally_optional = if relax_event_defaults {
        relax_defaulted_required_fields(&mut value)
    } else {
        HashSet::new()
    };

    let root: RootSchema = serde_json::from_value(value).expect("parse RootSchema");
    let mut type_space = TypeSpace::new(&TypeSpaceSettings::default());
    type_space
        .add_root_schema(root)
        .expect("generate typify types");

    let tokens = quote! { #type_space };
    let mut file: syn::File = syn::parse2(tokens).expect("parse generated rust AST");

    if relax_event_defaults {
        strip_non_optional_skip_serializing_if(&mut file, &originally_optional);
    }
    enforce_optional_field_constraints(&mut file, &constraints);
    wrap_untagged_enum_variants(&mut file, Some(enum_name));

    let resolved = resolve_enum_variants(&file, enum_name, &mapping);

    let enum_ident = format_ident!("{enum_name}");
    let match_arms = resolved.iter().map(|(wire_tag, variant_name)| {
        let variant_ident = format_ident!("{variant_name}");
        quote! {
            #wire_tag => ::serde::Deserialize::deserialize(deserializer)
                .map(#enum_ident::#variant_ident),
        }
    });

    let dispatch_tokens = quote! {
        pub(crate) fn deserialize_by_type<'de, D>(
            tag: &str,
            deserializer: D,
        ) -> ::std::result::Result<#enum_ident, D::Error>
        where
            D: ::serde::Deserializer<'de>,
        {
            match tag {
                #(#match_arms)*
                other => ::std::result::Result::Err(::serde::de::Error::custom(format!(
                    "unknown RPC discriminator: {other}"
                ))),
            }
        }
    };
    file.items
        .push(syn::parse2(dispatch_tokens).expect("parse deserialize_by_type"));

    if emit_event_type_str {
        let type_arms = resolved.iter().map(|(wire_tag, variant_name)| {
            let variant_ident = format_ident!("{variant_name}");
            quote! {
                Self::#variant_ident(_) => #wire_tag,
            }
        });
        let impl_tokens = quote! {
            impl #enum_ident {
                pub(crate) fn event_type_str(&self) -> &'static str {
                    match self {
                        #(#type_arms)*
                    }
                }
            }
        };
        file.items
            .push(syn::parse2(impl_tokens).expect("parse event_type_str impl"));
    }

    let rendered = quote! { #file };
    fs::write(out_path, rendered.to_string()).expect("write generated rust module");
}

fn extract_discriminator_mapping(schema: &serde_json::Value) -> BTreeMap<String, String> {
    let mapping = schema["discriminator"]["mapping"]
        .as_object()
        .expect("schema has discriminator.mapping");
    mapping
        .iter()
        .map(|(tag, ref_val)| {
            let def_name = ref_val
                .as_str()
                .and_then(|s| s.strip_prefix("#/$defs/"))
                .expect("mapping targets #/$defs/<Name>");
            (tag.clone(), def_name.to_owned())
        })
        .collect()
}

#[derive(Default)]
struct OptionalFieldConstraints {
    non_nullable: HashSet<(String, String)>,
    non_empty_arrays: HashSet<(String, String)>,
    presence_collections: HashSet<(String, String)>,
}

fn collect_optional_field_constraints(
    schema: &serde_json::Value,
    root_struct_name: Option<&str>,
) -> OptionalFieldConstraints {
    let mut constraints = OptionalFieldConstraints::default();

    if let Some(root_name) = root_struct_name {
        if let Some(obj) = schema.as_object() {
            collect_object_optional_constraints(root_name, obj, &mut constraints);
        }
    }

    if let Some(defs) = schema.get("$defs").and_then(|v| v.as_object()) {
        for (def_name, def_schema) in defs {
            if let Some(obj) = def_schema.as_object() {
                collect_object_optional_constraints(def_name, obj, &mut constraints);
            }
        }
    }

    constraints
}

fn collect_object_optional_constraints(
    struct_name: &str,
    def_obj: &serde_json::Map<String, serde_json::Value>,
    constraints: &mut OptionalFieldConstraints,
) {
    let Some(props) = def_obj.get("properties").and_then(|v| v.as_object()) else {
        return;
    };
    let required_set: HashSet<&str> = def_obj
        .get("required")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    for (prop_name, prop_schema) in props {
        if required_set.contains(prop_name.as_str()) {
            continue;
        }
        let non_nullable = !schema_allows_null(prop_schema);
        let non_empty_array = schema_is_non_empty_array(prop_schema);
        if non_nullable {
            constraints
                .non_nullable
                .insert((struct_name.to_owned(), prop_name.clone()));
        }
        if non_empty_array {
            constraints
                .non_empty_arrays
                .insert((struct_name.to_owned(), prop_name.clone()));
        } else if non_nullable
            && prop_schema.get("default").is_none()
            && schema_is_presence_collection(prop_schema)
        {
            constraints
                .presence_collections
                .insert((struct_name.to_owned(), prop_name.clone()));
        }
    }
}

fn schema_allows_null(schema: &serde_json::Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    match obj.get("type") {
        Some(serde_json::Value::String(t)) if t == "null" => return true,
        Some(serde_json::Value::Array(types))
            if types.iter().any(|t| t.as_str() == Some("null")) =>
        {
            return true;
        }
        _ => {}
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        obj.get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|branches| {
                branches
                    .iter()
                    .any(|branch| branch.get("type").and_then(|t| t.as_str()) == Some("null"))
            })
    })
}

fn schema_is_non_empty_array(schema: &serde_json::Value) -> bool {
    let is_non_empty_direct = |node: &serde_json::Value| {
        node.get("type").and_then(|t| t.as_str()) == Some("array")
            && node
                .get("minItems")
                .and_then(|m| m.as_u64())
                .is_some_and(|min| min >= 1)
    };
    if is_non_empty_direct(schema) {
        return true;
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        schema
            .get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|branches| branches.iter().any(is_non_empty_direct))
    })
}

fn schema_is_presence_collection(schema: &serde_json::Value) -> bool {
    let is_collection_direct =
        |node: &serde_json::Value| match node.get("type").and_then(|t| t.as_str()) {
            Some("array") => true,
            Some("object") => node.get("properties").is_none(),
            _ => false,
        };
    if is_collection_direct(schema) {
        return true;
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        schema
            .get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|branches| branches.iter().any(is_collection_direct))
    })
}

fn outer_type_ident(ty: &syn::Type) -> Option<String> {
    let syn::Type::Path(type_path) = ty else {
        return None;
    };
    type_path
        .path
        .segments
        .last()
        .map(|seg| seg.ident.to_string())
}

fn has_serde_flag_or_meta(attrs: &[Attribute], target: &str) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("serde") {
            return false;
        }
        let mut found = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident(target) {
                found = true;
            }
            if meta.input.peek(Token![=]) {
                let _: syn::Expr = meta.value()?.parse()?;
            }
            Ok(())
        });
        found
    })
}

fn enforce_optional_field_constraints(
    file: &mut syn::File,
    constraints: &OptionalFieldConstraints,
) {
    for item in &mut file.items {
        let Item::Struct(item_struct) = item else {
            continue;
        };
        let struct_name = item_struct.ident.to_string();
        let Fields::Named(fields) = &mut item_struct.fields else {
            continue;
        };
        for field in &mut fields.named {
            let rust_name = field
                .ident
                .as_ref()
                .map(std::string::ToString::to_string)
                .unwrap_or_default();
            let wire_name = serde_rename_of(&field.attrs).unwrap_or(rust_name);
            let key = (struct_name.clone(), wire_name);
            let outer_ty = outer_type_ident(&field.ty);

            if constraints.non_empty_arrays.contains(&key) {
                assert_eq!(
                    outer_ty.as_deref(),
                    Some("Vec"),
                    "expected Vec for non-empty optional array {struct_name}.{0}, found {outer_ty:?}",
                    key.1
                );
                assert!(
                    !has_serde_flag_or_meta(&field.attrs, "deserialize_with"),
                    "unexpected existing deserialize_with on {struct_name}.{}",
                    key.1
                );
                field.attrs.push(syn::parse_quote!(
                    #[serde(deserialize_with = "crate::strict_de::deserialize_non_empty_vec")]
                ));
            } else if constraints.presence_collections.contains(&key)
                && matches!(outer_ty.as_deref(), Some("Vec" | "HashMap"))
            {
                assert!(
                    !has_serde_flag_or_meta(&field.attrs, "deserialize_with"),
                    "unexpected existing deserialize_with on {struct_name}.{}",
                    key.1
                );
                let inner_ty = &field.ty;
                field.ty = syn::parse_quote!(::std::option::Option<#inner_ty>);
                strip_skip_serializing_if_from_attrs(&mut field.attrs);
                field.attrs.push(syn::parse_quote!(
                    #[serde(skip_serializing_if = "::std::option::Option::is_none")]
                ));
                field.attrs.push(syn::parse_quote!(
                    #[serde(deserialize_with = "crate::strict_de::deserialize_non_null_option")]
                ));
            } else if constraints.non_nullable.contains(&key)
                && outer_ty.as_deref() == Some("Option")
            {
                assert!(
                    !has_serde_flag_or_meta(&field.attrs, "deserialize_with"),
                    "unexpected existing deserialize_with on {struct_name}.{}",
                    key.1
                );
                field.attrs.push(syn::parse_quote!(
                    #[serde(deserialize_with = "crate::strict_de::deserialize_non_null_option")]
                ));
            }
        }
    }
}

fn wrap_untagged_enum_variants(file: &mut syn::File, top_level_enum_name: Option<&str>) {
    for item in &mut file.items {
        let Item::Enum(item_enum) = item else {
            continue;
        };
        if top_level_enum_name.is_some_and(|name| item_enum.ident == name) {
            continue;
        }
        if !has_serde_flag_or_meta(&item_enum.attrs, "untagged") {
            continue;
        }
        for variant in &mut item_enum.variants {
            if let Fields::Unnamed(unnamed) = &mut variant.fields {
                if unnamed.unnamed.len() == 1 {
                    let field = &mut unnamed.unnamed[0];
                    assert!(
                        !has_serde_flag_or_meta(&field.attrs, "deserialize_with"),
                        "unexpected existing deserialize_with on untagged variant {}::{}",
                        item_enum.ident,
                        variant.ident
                    );
                    field.attrs.push(syn::parse_quote!(
                        #[serde(deserialize_with = "crate::strict_de::deserialize_unique_keys")]
                    ));
                }
            }
        }
    }
}

fn relax_defaulted_required_fields(schema: &mut serde_json::Value) -> HashSet<(String, String)> {
    let mut originally_optional = HashSet::new();
    let Some(defs) = schema.get_mut("$defs").and_then(|v| v.as_object_mut()) else {
        return originally_optional;
    };

    for (def_name, def_schema) in defs.iter_mut() {
        let Some(def_obj) = def_schema.as_object_mut() else {
            continue;
        };
        let Some(props) = def_obj.get("properties").and_then(|v| v.as_object()) else {
            continue;
        };
        let required_set: HashSet<String> = def_obj
            .get("required")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        for prop_name in props.keys() {
            if !required_set.contains(prop_name) {
                originally_optional.insert((def_name.clone(), prop_name.clone()));
            }
        }

        let defaulted_keys: HashSet<String> = props
            .iter()
            .filter(|&(prop_name, prop_schema)| {
                prop_name != "type" && prop_schema.get("default").is_some()
            })
            .map(|(prop_name, _)| prop_name.clone())
            .collect();

        if defaulted_keys.is_empty() {
            continue;
        }
        if let Some(required) = def_obj.get_mut("required").and_then(|v| v.as_array_mut()) {
            required.retain(|item| {
                item.as_str()
                    .is_none_or(|name| !defaulted_keys.contains(name))
            });
        }
    }

    originally_optional
}

fn strip_non_optional_skip_serializing_if(
    file: &mut syn::File,
    originally_optional: &HashSet<(String, String)>,
) {
    for item in &mut file.items {
        let Item::Struct(item_struct) = item else {
            continue;
        };
        let struct_name = item_struct.ident.to_string();
        let Fields::Named(fields) = &mut item_struct.fields else {
            continue;
        };
        for field in &mut fields.named {
            let rust_name = field
                .ident
                .as_ref()
                .map(std::string::ToString::to_string)
                .unwrap_or_default();
            let wire_name = serde_rename_of(&field.attrs).unwrap_or(rust_name);
            if originally_optional.contains(&(struct_name.clone(), wire_name)) {
                continue;
            }
            strip_skip_serializing_if_from_attrs(&mut field.attrs);
        }
    }
}

fn serde_rename_of(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        let mut rename = None;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let value = meta.value()?;
                let lit: syn::LitStr = value.parse()?;
                rename = Some(lit.value());
            } else if meta.input.peek(Token![=]) {
                let _: syn::Expr = meta.value()?.parse()?;
            }
            Ok(())
        });
        if rename.is_some() {
            return rename;
        }
    }
    None
}

fn strip_skip_serializing_if_from_attrs(attrs: &mut Vec<Attribute>) {
    let mut updated = Vec::with_capacity(attrs.len());
    for mut attr in attrs.drain(..) {
        if !attr.path().is_ident("serde") {
            updated.push(attr);
            continue;
        }
        let Meta::List(list) = &attr.meta else {
            updated.push(attr);
            continue;
        };
        let metas: Punctuated<Meta, Token![,]> =
            match list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) {
                Ok(metas) => metas,
                Err(_) => {
                    updated.push(attr);
                    continue;
                }
            };
        let kept: Punctuated<Meta, Token![,]> = metas
            .into_iter()
            .filter(|meta| !meta.path().is_ident("skip_serializing_if"))
            .collect();
        if kept.is_empty() {
            continue;
        }
        let new_attr: Attribute = syn::parse_quote_spanned!(attr.span()=> #[serde(#kept)]);
        attr = new_attr;
        updated.push(attr);
    }
    *attrs = updated;
}

fn resolve_enum_variants(
    file: &syn::File,
    enum_name: &str,
    mapping: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let enum_item = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Enum(item_enum) if item_enum.ident == enum_name => Some(item_enum),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing generated enum {enum_name}"));

    let mut by_inner_type = BTreeMap::new();
    let mut by_variant_name = HashSet::new();
    for variant in &enum_item.variants {
        let vname = variant.ident.to_string();
        by_variant_name.insert(vname.clone());
        if let Fields::Unnamed(unnamed) = &variant.fields {
            if unnamed.unnamed.len() == 1 {
                if let syn::Type::Path(type_path) = &unnamed.unnamed[0].ty {
                    if let Some(seg) = type_path.path.segments.last() {
                        by_inner_type.insert(seg.ident.to_string(), vname);
                    }
                }
            }
        }
    }

    mapping
        .iter()
        .map(|(tag, def_name)| {
            let variant_name = by_inner_type
                .get(def_name)
                .cloned()
                .or_else(|| by_variant_name.contains(def_name).then(|| def_name.clone()))
                .unwrap_or_else(|| {
                    panic!(
                        "enum {enum_name} missing variant for {def_name} (tag {tag}); available inner types: {by_inner_type:?}, variant names: {by_variant_name:?}"
                    )
                });
            (tag.clone(), variant_name)
        })
        .collect()
}
