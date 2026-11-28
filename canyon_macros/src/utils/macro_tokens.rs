use crate::utils::{
    canyon_crud_attribute::CrudAttribute, primary_key_attribute::PrimaryKeyAttribute,
};
use canyon_entities::column_options::{ColumnOptions, ForeignKeyOption};
use proc_macro2::Ident;
use syn::ext::IdentExt;
use syn::{Attribute, DeriveInput, Field, Fields, Generics, Type, Visibility};

/// Provides a convenient way of store the data for the TokenStream
/// received on a macro
#[allow(dead_code)]
pub struct MacroTokens<'a> {
    pub vis: &'a Visibility,
    pub ty: &'a Ident,
    pub generics: &'a Generics,
    pub attrs: &'a Vec<Attribute>,
    pub fields: &'a Fields,
    pub(crate) canyon_crud_attribute: Option<CrudAttribute>,
    pub(crate) primary_key_attribute: Option<PrimaryKeyAttribute<'a>>,
}

impl<'a> MacroTokens<'a> {
    pub fn new(ast: &'a DeriveInput) -> Result<Self, syn::Error> {
        if let syn::Data::Struct(ref s) = ast.data {
            if !matches!(s.fields, Fields::Named(_)) {
                return Err(syn::Error::new_spanned(
                    &ast.ident,
                    "Canyon derives require a struct with named fields",
                ));
            }

            let attrs = &ast.attrs;

            let primary_key_attribute = __details::find_primary_key_field_annotation(&s.fields)
                .map(PrimaryKeyAttribute::from);

            let mut canyon_crud_attribute = None;
            for attr in attrs {
                if attr.path().is_ident("canyon_crud") {
                    canyon_crud_attribute = Some(attr.parse_args::<CrudAttribute>()?);
                }
            }

            Ok(Self {
                vis: &ast.vis,
                ty: &ast.ident,
                generics: &ast.generics,
                attrs: &ast.attrs,
                fields: &s.fields,
                canyon_crud_attribute,
                primary_key_attribute,
            })
        } else {
            __details::raise_crud_only_for_structs_err()
        }
    }

    pub fn retrieve_mapping_target_type(&self) -> &Option<Ident> {
        if let Some(canyon_crud_attribute) = &self.canyon_crud_attribute {
            &canyon_crud_attribute.maps_to
        } else {
            &None
        }
    }

    #[cfg(any(feature = "postgres", feature = "mssql", feature = "mysql"))]
    pub fn fields(&self) -> Vec<(Visibility, Ident, Type)> {
        self.fields
            .iter()
            .map(|field| {
                (
                    field.vis.clone(),
                    field.ident.clone().unwrap(),
                    field.clone().ty,
                )
            })
            .collect::<Vec<_>>()
    }

    /// Gives a Vec of tuples that contains the name and
    /// the type of every field on a Struct
    pub fn fields_with_types(&self) -> Vec<(&Ident, &Type)> {
        self.fields
            .iter()
            .map(|field| (field.ident.as_ref().unwrap(), &field.ty))
            .collect::<Vec<_>>()
    }

    pub fn get_struct_fields_as_table_column_pairs(
        &self,
        table_name: &str,
    ) -> Vec<(String, String)> {
        self.fields
            .iter()
            .map(|field| {
                let column_name = field.ident.as_ref().unwrap().unraw().to_string();
                (table_name.to_owned(), column_name)
            })
            .collect()
    }

    pub fn get_columns_skipping_pk(&self) -> impl Iterator<Item = &Field> {
        let primary_key = self.primary_key_attribute.as_ref().map(|pk| &pk.ident);

        self.fields.iter().filter(move |field| {
            !matches!(
                (primary_key, field.ident.as_ref()),
                (Some(pk), Some(field_ident))
                    if field_ident == *pk && __details::primary_key_is_autoincremental(field)
            )
        })
    }

    pub fn get_struct_fields_as_table_column_pairs_skipping_pk(
        &self,
        table_name: &str,
    ) -> Vec<(String, String)> {
        self.get_columns_skipping_pk()
            .map(|field| {
                let column_name = field
                    .ident
                    .as_ref()
                    .expect("Struct fields must be named")
                    .unraw()
                    .to_string();

                (table_name.to_owned(), column_name)
            })
            .collect()
    }

    /// Returns a collection with all the [`syn::Ident`] for all the type members, skipping (if present)
    /// the field which is annotated with #[primary_key]
    pub fn get_fields_idents_skipping_pk(&self) -> impl Iterator<Item = &Ident> {
        self.get_columns_skipping_pk()
            .map(|field| field.ident.as_ref().unwrap())
    }

    pub fn get_primary_key_field_annotation(&self) -> Option<&PrimaryKeyAttribute<'a>> {
        self.primary_key_attribute.as_ref()
    }

    /// Utility for find the primary key attribute (if exists) and the
    /// column name (field) which belongs
    pub fn get_primary_key_annotation(&self) -> Option<String> {
        self.get_primary_key_field_annotation()
            .map(|attr| attr.ident.unraw().to_string())
    }

    pub fn get_primary_key_ident_and_type(&self) -> Option<(&Ident, &Type)> {
        let primary_key = self.get_primary_key_field_annotation()?.ident;
        self.fields_with_types()
            .into_iter()
            .find(|(i, _t)| *i == primary_key)
    }

    /// Utility for find the foreign keys (if any)
    pub fn get_fk_annotations(&self) -> syn::Result<Vec<(&Ident, ForeignKeyOption)>> {
        let mut foreign_key_annotations = Vec::new();

        let reported_by_entity = self
            .attrs
            .iter()
            .any(crate::utils::helpers::__impl::is_canyon_entity_attr);

        for field in self.fields {
            let options = match ColumnOptions::from_attrs(&field.attrs) {
                Ok(options) => options,
                // `#[canyon_entity]` reports it: one error per mistake
                Err(_) if reported_by_entity => continue,
                Err(error) => return Err(error),
            };
            if let Some(foreign_key) = options.foreign_key {
                let field_ident = field.ident.as_ref().ok_or_else(|| {
                    syn::Error::new_spanned(field, "Canyon derives require named fields")
                })?;
                foreign_key_annotations.push((field_ident, foreign_key));
            }
        }

        Ok(foreign_key_annotations)
    }
}

#[cfg(test)]
mod tests {
    use super::MacroTokens;
    use syn::DeriveInput;

    #[test]
    fn rejects_unnamed_and_unit_structs_with_a_diagnostic() {
        for source in ["struct Tuple(i64);", "struct Unit;"] {
            let ast = syn::parse_str::<DeriveInput>(source).unwrap();
            let error = MacroTokens::new(&ast).err().unwrap();

            assert_eq!(
                error.to_string(),
                "Canyon derives require a struct with named fields"
            );
        }
    }
}

mod __details {
    use crate::utils::macro_tokens::MacroTokens;
    use canyon_entities::column_options::ColumnOptions;
    use proc_macro2::Span;
    use syn::{Field, Fields};

    // Option errors are reported by `#[canyon_entity]`; the derives ignore them
    // so that one mistake shows one error.
    pub(super) fn find_primary_key_field_annotation(fields: &Fields) -> Option<&Field> {
        fields.iter().find(|field| {
            ColumnOptions::from_attrs(&field.attrs)
                .ok()
                .and_then(|options| options.primary_key)
                .is_some()
        })
    }

    pub(super) fn primary_key_is_autoincremental(field: &Field) -> bool {
        ColumnOptions::from_attrs(&field.attrs)
            .ok()
            .and_then(|options| options.primary_key)
            .is_none_or(|primary_key| primary_key.autoincremental)
    }

    pub(crate) fn raise_crud_only_for_structs_err<'a>() -> Result<MacroTokens<'a>, syn::Error> {
        Err(syn::Error::new(
            Span::call_site(),
            "Crud may only be implemented for structs",
        ))
    }
}
