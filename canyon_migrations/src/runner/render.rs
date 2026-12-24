//! Turns the plan into SQL, one op at a time, each one on the database as the ops before
//! it leave it.

use super::Staged;
use crate::dialect::{DdlDialect, LowerError};
use crate::error::MigrationError;
use crate::introspect::Catalog;
use crate::model::{ForeignKey, QualifiedName};
use crate::op::{Ctx, Op};
use crate::planning::PlannedOp;
use crate::planning::simulate::{Rules, apply_op};
use crate::report::RenderedOp;

impl Staged {
    /// The statements of the plan, in order.
    ///
    /// # Errors
    /// The plan has conflicts, or an op can't be written for this backend.
    pub fn render<D: DdlDialect>(&self) -> Result<Vec<RenderedOp>, MigrationError> {
        match &self.outcome {
            Ok(ops) => render_ops::<D>(ops, &self.catalog, &self.datasource),
            Err(conflicts) => Err(MigrationError::Conflicts(vec![(
                self.datasource.clone(),
                conflicts.clone(),
            )])),
        }
    }
}

/// Each op becomes SQL for the database as it is when the op runs: the one we read, with
/// the ops before it applied. That way a rename only renames the constraints that are
/// still there, and a backend that writes a whole column again (SQL Server, MySQL) uses
/// the type the column has at that point.
/// Where every ADD FOREIGN KEY copies the table (MySQL), the adds of one table that come
/// one after the other become one statement, on the first of them, and the others have
/// none. If that statement fails, none of them ran, like with any single statement.
pub(super) fn render_ops<D: DdlDialect>(
    ops: &[PlannedOp],
    catalog: &Catalog,
    datasource: &str,
) -> Result<Vec<RenderedOp>, MigrationError> {
    let lower_error = |source| MigrationError::Lower {
        datasource: datasource.to_owned(),
        source,
    };
    let mut state = catalog.model.clone();
    let mut out = Vec::with_capacity(ops.len());
    // How many ops are left in the current group, and the index of its first op
    let (mut grouped, mut head) = (0, 0);
    for (i, planned) in ops.iter().enumerate() {
        let ctx = Ctx {
            default_schema: &catalog.default_schema,
            no_backslash_escapes: catalog.no_backslash_escapes,
            actual: &state,
        };
        let (statements, grouped_with) = if grouped > 0 {
            grouped -= 1;
            (Vec::new(), Some(head))
        } else if let Some((table, keys)) =
            same_table_adds::<D>(&ops[i..]).filter(|(_, keys)| keys.len() > 1)
        {
            (grouped, head) = (keys.len() - 1, i);
            let statements = D::add_foreign_keys(table, &keys, &ctx).map_err(lower_error)?;
            (statements, None)
        } else {
            (D::lower(&planned.op, &ctx).map_err(lower_error)?, None)
        };
        out.push(RenderedOp {
            phase: planned.phase,
            description: planned.op.describe(),
            statements,
            grouped_with,
        });
        apply_op(&mut state, &planned.op, Rules::of::<D>())
            .map_err(|detail| lower_error(LowerError::MissingActual(detail)))?;
    }
    Ok(out)
}

/// The foreign keys that `ops` adds to one table one after the other, from its first op,
/// on a backend where each add copies the table (`DdlDialect::ADDING_FOREIGN_KEY_COPIES`).
fn same_table_adds<D: DdlDialect>(ops: &[PlannedOp]) -> Option<(&QualifiedName, Vec<&ForeignKey>)> {
    let Some(Op::AddForeignKey { table, .. }) = ops.first().map(|p| &p.op) else {
        return None;
    };
    if !D::ADDING_FOREIGN_KEY_COPIES {
        return None;
    }
    let keys = (ops.iter())
        .map_while(|p| match &p.op {
            Op::AddForeignKey { table: t, key } if t == table => Some(key),
            _ => None,
        })
        .collect();
    Some((table, keys))
}

#[cfg(test)]
mod tests {
    #![cfg_attr(
        not(all(feature = "postgres", feature = "mysql")),
        allow(dead_code, unused_imports)
    )]
    use super::*;
    use crate::dialect::fk_name;
    use crate::model::{NameRules, SchemaModel, TableDef};
    use crate::op::{Op, ServerVersion};
    use crate::planning::{Risk, phase};
    use crate::test_support::{id, q};
    use canyon_core::types::SqlType;

    fn planned(op: Op) -> PlannedOp {
        PlannedOp {
            phase: phase(&op),
            op,
            risk: Risk::Safe,
        }
    }

    fn catalog(model: SchemaModel) -> Catalog {
        Catalog {
            server: Some(ServerVersion {
                major: 14,
                minor: 0,
                patch: 0,
            }),
            default_schema: "public".into(),
            existing_schemas: Vec::new(),
            no_backslash_escapes: false,
            names: NameRules::default(),
            canyon_tables: Vec::new(),
            model,
        }
    }

    // The key is dropped in phase 1, so the rename in phase 2 must not rename it again
    #[cfg(feature = "postgres")]
    #[test]
    fn a_dropped_key_is_not_renamed_with_its_table() {
        use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
        let mut player = TableDef::builder("Player", "player")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .column("league", SqlType::Int, false)
            .foreign_key("league", "id")
            .build()
            .unwrap();
        let fk = fk_name(&q("player"), &[id("league")]);
        player.foreign_keys[0].name = Some(fk.clone());
        let league = TableDef::builder("League", "league")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .build()
            .unwrap();
        let model = SchemaModel::from_tables(vec![player, league]).unwrap();
        let ops = [
            planned(Op::DropForeignKey {
                table: q("player"),
                name: fk.clone(),
            }),
            planned(Op::RenameTable {
                from: q("player"),
                to: id("gamer"),
                names_taken: Vec::new(),
            }),
        ];
        let rendered = render_ops::<PgDialect>(&ops, &catalog(model.clone()), "ds").unwrap();
        assert_eq!(rendered.len(), 2);
        let rename: Vec<&str> = rendered[1]
            .statements
            .iter()
            .map(|s| s.sql.as_str())
            .collect();
        assert!(
            rename.iter().all(|sql| !sql.contains(fk.as_str())),
            "{rename:?}"
        );
        // On the database as we read it, the rename would rename the dropped key too
        let alone = render_ops::<PgDialect>(&ops[1..], &catalog(model), "ds").unwrap();
        assert!(
            (alone[0].statements.iter()).any(|s| s.sql.contains(fk.as_str())),
            "the check above would prove nothing"
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn an_op_that_does_not_fit_the_database_is_an_error() {
        use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
        let ops = [planned(Op::DropColumn {
            table: q("nowhere"),
            column: id("id"),
        })];
        let err =
            render_ops::<PgDialect>(&ops, &catalog(SchemaModel::default()), "ds").unwrap_err();
        assert!(matches!(err, MigrationError::Lower { .. }), "{err:?}");
    }

    fn with_fks(name: &str, fks: &[(&str, &str)]) -> TableDef {
        let mut b = TableDef::builder("", name)
            .column("id", SqlType::Int, false)
            .primary_key(None);
        for (column, target) in fks {
            b = b
                .column(column, SqlType::Int, true)
                .foreign_key(target, "id");
        }
        b.build().unwrap()
    }

    // On MySQL every ADD FOREIGN KEY copies the table, so we add all the keys of a table in one ALTER
    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_adds_the_keys_of_a_table_in_one_statement() {
        use canyon_core::query::querybuilder::syntax::dialect::MySql;
        let a = with_fks("a", &[]);
        let want_b = with_fks("b", &[("x", "a"), ("y", "a")]);
        let want_c = with_fks("c", &[("z", "a")]);
        let mut bare_b = want_b.clone();
        bare_b.foreign_keys.clear();
        let mut bare_c = want_c.clone();
        bare_c.foreign_keys.clear();
        let model = SchemaModel::from_tables(vec![a, bare_b, bare_c]).unwrap();
        let add = |t: &TableDef, i: usize| {
            planned(Op::AddForeignKey {
                table: t.name.clone(),
                key: t.foreign_keys[i].clone(),
            })
        };
        let ops = [add(&want_b, 0), add(&want_b, 1), add(&want_c, 0)];
        let mut cat = catalog(model);
        cat.default_schema = "main".into();
        let rendered = render_ops::<MySql>(&ops, &cat, "ds").unwrap();
        let sql: Vec<Vec<&str>> = (rendered.iter())
            .map(|r| r.statements.iter().map(|s| s.sql.as_str()).collect())
            .collect();
        assert_eq!(
            sql,
            [
                vec![
                    "ALTER TABLE `b` ADD CONSTRAINT `b_x_fkey` FOREIGN KEY (`x`) REFERENCES `a` (`id`), ADD CONSTRAINT `b_y_fkey` FOREIGN KEY (`y`) REFERENCES `a` (`id`)"
                ],
                vec![],
                vec![
                    "ALTER TABLE `c` ADD CONSTRAINT `c_z_fkey` FOREIGN KEY (`z`) REFERENCES `a` (`id`)"
                ],
            ]
        );
        // Every op still has its own line
        assert_eq!(rendered[1].description, ops[1].op.describe());
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn other_backends_add_one_key_per_statement() {
        use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
        let a = with_fks("a", &[]);
        let want = with_fks("b", &[("x", "a"), ("y", "a")]);
        let mut bare = want.clone();
        bare.foreign_keys.clear();
        let model = SchemaModel::from_tables(vec![a, bare]).unwrap();
        let ops: Vec<PlannedOp> = (want.foreign_keys.iter())
            .map(|k| {
                planned(Op::AddForeignKey {
                    table: want.name.clone(),
                    key: k.clone(),
                })
            })
            .collect();
        let rendered = render_ops::<PgDialect>(&ops, &catalog(model), "ds").unwrap();
        assert!(
            rendered.iter().all(|r| r.statements.len() == 1),
            "{rendered:?}"
        );
    }
}
