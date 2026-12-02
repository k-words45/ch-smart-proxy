use std::collections::HashMap;

use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName,
    Query, TableAlias, TableFactor,
};

// ── Table / column name helpers ───────────────────────────────────────────────

/// Returns `(canonical_name, effective_ref)` for a plain table reference.
///
/// `effective_ref` is the alias when present, otherwise the last component of
/// the table name. It is what column references elsewhere in the query use to
/// qualify columns from this table.
pub fn table_name_and_ref(relation: &TableFactor) -> Option<(ObjectName, String)> {
    match relation {
        TableFactor::Table { name, alias, .. } => {
            let eff = match alias {
                Some(TableAlias { name: a, columns, .. }) if columns.is_empty() => a.value.clone(),
                None => name.0.last()?.as_ident()?.value.clone(),
                _ => return None,
            };
            Some((name.clone(), eff))
        }
        _ => None,
    }
}

/// Check if a subquery is a simple passthrough (SELECT only, no WHERE/GROUP BY/etc).
/// Returns `Some(())` if the subquery is a simple SELECT that just passes through columns.
pub fn passthrough_subquery(query: &Query) -> Option<()> {
    use sqlparser::ast::{GroupByExpr, SetExpr};
    // Only allow a simple SELECT with no filtering or aggregation
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || query.fetch.is_some()
    {
        return None;
    }
    match query.body.as_ref() {
        SetExpr::Select(s) => {
            let sel = s.as_ref();
            let gby_empty = match &sel.group_by {
                GroupByExpr::Expressions(v, _) => v.is_empty(),
                _ => false,
            };
            if sel.selection.is_some()
                || !gby_empty
                || sel.having.is_some()
                || sel.distinct.is_some()
            {
                return None;
            }
            Some(())
        }
        _ => None,
    }
}

/// Convert an `ObjectName` to a dot-joined lowercase string, e.g. `"kwords.sites"`.
pub fn object_name_to_str(name: &ObjectName) -> String {
    name.0
        .iter()
        .filter_map(|p| p.as_ident())
        .map(|i| i.value.to_lowercase())
        .collect::<Vec<_>>()
        .join(".")
}

/// Extract the last component of a function name (e.g., `db.schema.fn` → `fn`).
pub fn fn_last_name(name: &sqlparser::ast::ObjectName) -> &str {
    name.0.last().map(|p| p.as_ident().map(|i| i.value.as_str()).unwrap_or("")).unwrap_or("")
}

/// Extract `(qualifier, column)` from `tbl.col` or `db.tbl.col`.
/// Returns the last qualifier before the column name.
pub fn qualified_col(expr: &Expr) -> Option<(Ident, Ident)> {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let col = parts.last()?.clone();
            let tbl = parts[parts.len() - 2].clone();
            Some((tbl, col))
        }
        _ => None,
    }
}

/// Build a `db`.`table`.`col` compound identifier.
pub fn qualified_col_expr(table: &ObjectName, col: &Ident) -> Expr {
    let mut parts: Vec<Ident> = table.0.iter().filter_map(|p| p.as_ident().cloned()).collect();
    parts.push(col.clone());
    Expr::CompoundIdentifier(parts)
}

/// Case-insensitive comparison of an `Ident` value against a `&str`.
pub fn ident_matches(ident: &Ident, s: &str) -> bool {
    ident.value.eq_ignore_ascii_case(s)
}

// ── WHERE predicate helpers ───────────────────────────────────────────────────

/// Flatten a tree of AND-joined expressions into a flat list, stripping
/// redundant `Expr::Nested` wrappers along the way.
pub fn collect_and_predicates<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            collect_and_predicates(left, out);
            collect_and_predicates(right, out);
        }
        Expr::Nested(inner) => collect_and_predicates(inner, out),
        other => out.push(other),
    }
}

/// Returns `true` if `expr` contains any column reference whose table qualifier
/// matches `tref` (case-insensitive).
#[allow(dead_code)]
pub fn refs_table(expr: &Expr, tref: &str) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            parts[parts.len() - 2].value.eq_ignore_ascii_case(tref)
        }
        Expr::BinaryOp { left, right, .. } => refs_table(left, tref) || refs_table(right, tref),
        Expr::UnaryOp { expr: e, .. } | Expr::IsNull(e) | Expr::IsNotNull(e) | Expr::Nested(e) => {
            refs_table(e, tref)
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &f.args {
                list.args.iter().any(|a| {
                    matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) if refs_table(e, tref))
                })
            } else {
                false
            }
        }
        Expr::Like { expr: e, .. } | Expr::ILike { expr: e, .. } => refs_table(e, tref),
        _ => false,
    }
}

// ── Expression rewriting ──────────────────────────────────────────────────────

/// Recursively rewrite `expr`, replacing any `CompoundIdentifier` whose table
/// qualifier matches `old_ref` with a fully-qualified `new_table.col` reference.
///
/// Used to expand alias-qualified column refs (e.g. `c.name`) to their
/// canonical form (`kwords.companies.name`) in the rewritten query.
pub fn rewrite_col_refs(expr: &Expr, old_ref: &str, new_table: &ObjectName) -> Expr {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let tbl = &parts[parts.len() - 2];
            let col = parts.last().unwrap();
            if ident_matches(tbl, old_ref) {
                qualified_col_expr(new_table, col)
            } else {
                expr.clone()
            }
        }
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(rewrite_col_refs(left, old_ref, new_table)),
            op: op.clone(),
            right: Box::new(rewrite_col_refs(right, old_ref, new_table)),
        },
        Expr::Function(f) => {
            use sqlparser::ast::{Function, FunctionArgumentList, FunctionArguments};
            let new_args = match &f.args {
                FunctionArguments::List(list) => FunctionArguments::List(FunctionArgumentList {
                    args: list
                        .args
                        .iter()
                        .map(|a| match a {
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => FunctionArg::Unnamed(
                                FunctionArgExpr::Expr(rewrite_col_refs(e, old_ref, new_table)),
                            ),
                            other => other.clone(),
                        })
                        .collect(),
                    ..list.clone()
                }),
                other => other.clone(),
            };
            Expr::Function(Function { args: new_args, ..f.clone() })
        }
        Expr::Like { expr: e, pattern, negated, escape_char, any } => Expr::Like {
            expr: Box::new(rewrite_col_refs(e, old_ref, new_table)),
            pattern: pattern.clone(),
            negated: *negated,
            escape_char: escape_char.clone(),
            any: *any,
        },
        Expr::ILike { expr: e, pattern, negated, escape_char, any } => Expr::ILike {
            expr: Box::new(rewrite_col_refs(e, old_ref, new_table)),
            pattern: pattern.clone(),
            negated: *negated,
            escape_char: escape_char.clone(),
            any: *any,
        },
        Expr::Nested(inner) => Expr::Nested(Box::new(rewrite_col_refs(inner, old_ref, new_table))),
        other => other.clone(),
    }
}

/// Fallible, column-resolving variant of [`rewrite_col_refs`].
///
/// Replaces every `old_ref.x` with `new_table.<cols[x]>`, where `cols` maps a
/// lowercase column alias to the real column name. The replacement column keeps
/// the quote style of the original reference. References qualified by another
/// table are kept unchanged.
///
/// Conservative by design, returns `None` when:
/// - an `old_ref.x` reference has no entry in `cols`;
/// - an unqualified column reference is found (its side would be ambiguous);
/// - an expression shape outside the handled set is found.
pub fn try_rewrite_col_refs(
    expr: &Expr,
    old_ref: &str,
    new_table: &ObjectName,
    cols: &HashMap<String, Ident>,
) -> Option<Expr> {
    let rec = |e: &Expr| try_rewrite_col_refs(e, old_ref, new_table, cols).map(Box::new);
    Some(match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let tbl = &parts[parts.len() - 2];
            let col = parts.last()?;
            if !ident_matches(tbl, old_ref) {
                return Some(expr.clone());
            }
            let real = cols.get(&col.value.to_lowercase())?;
            qualified_col_expr(new_table, &Ident { value: real.value.clone(), ..col.clone() })
        }
        Expr::Value(_) => expr.clone(),
        Expr::BinaryOp { left, op, right } => {
            Expr::BinaryOp { left: rec(left)?, op: op.clone(), right: rec(right)? }
        }
        Expr::UnaryOp { op, expr: e } => Expr::UnaryOp { op: *op, expr: rec(e)? },
        Expr::Nested(e) => Expr::Nested(rec(e)?),
        Expr::IsNull(e) => Expr::IsNull(rec(e)?),
        Expr::IsNotNull(e) => Expr::IsNotNull(rec(e)?),
        Expr::Function(f) => {
            use sqlparser::ast::{Function, FunctionArgumentList};
            let FunctionArguments::List(list) = &f.args else { return None };
            let args = list
                .args
                .iter()
                .map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(*rec(e)?)))
                    }
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Expr::Function(Function {
                args: FunctionArguments::List(FunctionArgumentList { args, ..list.clone() }),
                ..f.clone()
            })
        }
        Expr::Like { expr: e, pattern, negated, escape_char, any } => Expr::Like {
            expr: rec(e)?,
            pattern: rec(pattern)?,
            negated: *negated,
            escape_char: escape_char.clone(),
            any: *any,
        },
        Expr::ILike { expr: e, pattern, negated, escape_char, any } => Expr::ILike {
            expr: rec(e)?,
            pattern: rec(pattern)?,
            negated: *negated,
            escape_char: escape_char.clone(),
            any: *any,
        },
        _ => return None,
    })
}
