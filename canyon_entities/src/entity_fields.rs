use partialdebug::placeholder::PartialDebug;
use proc_macro2::Ident;
use quote::ToTokens;
use std::convert::TryFrom;
use syn::{Attribute, Field, Type};

use super::column_options::ColumnOptions;
/// Represents any of the fields and annotations (if any valid annotation) found for an Rust struct
#[derive(PartialDebug, Clone)]
pub struct EntityField {
    pub name: Ident,
    pub field_type: Type,
    pub options: ColumnOptions,
    /// The field's doc comments, kept on the regenerated struct.
    pub docs: Vec<Attribute>,
}

impl EntityField {
    pub fn new(name: &Ident, raw_helper_attributes: &[Attribute], ty: &Type) -> syn::Result<Self> {
        let mut docs = Vec::new();
        for attr in raw_helper_attributes {
            if attr.path().is_ident("doc") {
                docs.push(attr.clone());
            } else if !ColumnOptions::is_canyon_attr(attr) {
                // other crates' attributes on entity fields were an error before: keep that behaviour
                let path = attr.path().to_token_stream().to_string().replace(' ', "");
                return Err(syn::Error::new_spanned(
                    attr,
                    format!("Unknown attribute `{path}`"),
                ));
            }
        }

        Ok(Self {
            name: name.clone(),
            field_type: ty.clone(),
            options: ColumnOptions::from_attrs(raw_helper_attributes)?,
            docs,
        })
    }
}

impl TryFrom<&Field> for EntityField {
    type Error = syn::Error;

    fn try_from(field: &Field) -> Result<Self, Self::Error> {
        let name = field.ident.as_ref().ok_or_else(|| {
            syn::Error::new_spanned(
                field.to_token_stream(),
                "Expected a structure with named fields, unnamed field given",
            )
        })?;

        Self::new(name, &field.attrs, &field.ty)
    }
}
