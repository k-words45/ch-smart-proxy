//! Rewrites Metabase "dimension search" queries by eliminating a redundant join.
//!
//! ## Pattern
//!
//! ```sql
//! SELECT  <dim>.<id>    AS <id_alias>,
//!         <dim>.<name>  AS <name_alias>
//! FROM    <dim_table>   [AS <dim_alias>]
//! [LEFT|INNER] JOIN <anything>  [AS <join_alias>]
//!   ON  <dim>.<id> = <join>.<fk>
//! WHERE   [join-only predicates  -- dropped or translated via FK map]
//!   AND   [dim-only predicates   -- kept]
//! [GROUP BY / ORDER BY / LIMIT   -- preserved]
//! ```
//!
//! Conditions for a safe rewrite:
//! 1. Exactly one JOIN.
//! 2. Exactly two SELECT columns: one id, one name, both from the dim table.
//!    The join-side FK (equal to the dim PK via the equi-join) is also accepted
//!    and replaced with the dim PK in the output.
//! 3. No WHERE predicate references both table sides simultaneously.
//!    Join-only predicates are either translated via the FK map or silently dropped.
//!
//! ## Rewritten to
//!
//! ```sql
//! SELECT  <dim_table>.<id>    AS <id_alias>,
//!         <dim_table>.<name>  AS <name_alias>
//! FROM    <dim_table>
//! WHERE   <dim-only predicates> [AND <translated join predicates>]
//! GROUP BY <dim_table>.<id>, <dim_table>.<name>
//! [ORDER BY / LIMIT — preserved]
//! ```
//!
//! ## Mirrored pattern
//!
//! Newer Metabase versions put the fact table in FROM and join the dimension
//! as a passthrough subquery:
//!
//! ```sql
//! SELECT  <fact>.<fk>        AS <id_alias>,
//!         <dim_alias>.<name> AS <name_alias>
//! FROM    <fact_table>
//! [LEFT|INNER] JOIN (SELECT <dim_table>.<col> [AS <col_alias>], ... FROM <dim_table>) AS <dim_alias>
//!   ON  <fact>.<fk> = <dim_alias>.<pk_alias>
//! WHERE ...
//! ```
//!
//! When the original pattern does not match, the query is normalized to the
//! original orientation (dim table in FROM, fact table joined, every
//! `<dim_alias>.<col_alias>` resolved to `<dim_table>.<col>`) and matched again,
//! so the same conditions and the same output apply. Normalization bails on
//! unqualified column references, unknown dim aliases, computed dim columns and
//! fact/dim tables sharing the same name.

use std::collections::HashMap;

use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident,
    Join, JoinConstraint, JoinOperator, ObjectName, OrderBy, OrderByExpr, OrderByKind, Query,
    Select, SelectFlavor, SelectItem, SetExpr, Statement, TableAlias, TableFactor, TableWithJoins,
};

use crate::rewrite::{ForeignKeyMap, RewriteRule, util};

// ── Rule ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct MetabaseDimSearchRule {
    fk_map: ForeignKeyMap,
}

impl MetabaseDimSearchRule {
    pub fn new_with_fk_map(fk_map: ForeignKeyMap) -> Self {
        Self { fk_map }
    }
}

impl RewriteRule for MetabaseDimSearchRule {
    fn name(&self) -> &'static str {
        "metabase_dim_search"
    }

    fn try_rewrite(&self, stmt: &Statement) -> Option<Statement> {
        let query = match stmt {
            Statement::Query(q) => q.as_ref(),
            _ => return None,
        };
        let select = match query.body.as_ref() {
            SetExpr::Select(s) => s.as_ref(),
            _ => return None,
        };
        if let Some(m) = extract_match(select, &self.fk_map) {
            return Some(Statement::Query(Box::new(build_query(&m, query))));
        }

        // Mirrored shape: normalize to the original orientation, then match again.
        let normalized = normalize_mirrored(query)?;
        let SetExpr::Select(select) = normalized.body.as_ref() else { return None };
        let m = extract_match(select, &self.fk_map)?;
        Some(Statement::Query(Box::new(build_query(&m, &normalized))))
    }
}

// ── Mirrored shape normalization ──────────────────────────────────────────────

/// Turn the mirrored shape (fact table in FROM, dim passthrough subquery joined)
/// into the equivalent original orientation: dim table in FROM, fact table
/// joined, and every `<dim_alias>.<col_alias>` resolved to `db.dim_table.real_col`
/// in the projection, ON clause, WHERE and ORDER BY.
///
/// Returns `None` on any unexpected shape, including unqualified column refs
/// (whose side would be ambiguous) and dim aliases the subquery does not expose.
fn normalize_mirrored(query: &Query) -> Option<Query> {
    let SetExpr::Select(select) = query.body.as_ref() else { return None };
    if select.having.is_some() || select.prewhere.is_some() {
        return None;
    }
    let [from] = select.from.as_slice() else { return None };
    let [join] = from.joins.as_slice() else { return None };
    let (_, fact_ref) = util::table_name_and_ref(&from.relation)?;

    let TableFactor::Derived {
        subquery,
        alias: Some(TableAlias { name: dim_alias, columns, .. }),
        ..
    } = &join.relation
    else {
        return None;
    };
    if !columns.is_empty() {
        return None;
    }
    let (dim_table, cols) = dim_subquery_columns(subquery)?;
    let dim_ref = &dim_table.0.last()?.as_ident()?.value;
    if dim_ref.eq_ignore_ascii_case(&fact_ref) {
        return None;
    }

    let rw = |e: &Expr| util::try_rewrite_col_refs(e, &dim_alias.value, &dim_table, &cols);

    let join_operator = match &join.join_operator {
        JoinOperator::Inner(JoinConstraint::On(e)) => {
            JoinOperator::Inner(JoinConstraint::On(rw(e)?))
        }
        JoinOperator::Left(JoinConstraint::On(e)) => JoinOperator::Left(JoinConstraint::On(rw(e)?)),
        JoinOperator::LeftOuter(JoinConstraint::On(e)) => {
            JoinOperator::LeftOuter(JoinConstraint::On(rw(e)?))
        }
        _ => return None,
    };

    let projection = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias } => {
                Some(SelectItem::ExprWithAlias { expr: rw(expr)?, alias: alias.clone() })
            }
            SelectItem::UnnamedExpr(expr) => Some(SelectItem::UnnamedExpr(rw(expr)?)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;

    let selection = match &select.selection {
        Some(e) => Some(rw(e)?),
        None => None,
    };

    let order_by = match &query.order_by {
        Some(ob) => {
            let OrderByKind::Expressions(exprs) = &ob.kind else { return None };
            let exprs = exprs
                .iter()
                .map(|o| Some(OrderByExpr { expr: rw(&o.expr)?, ..o.clone() }))
                .collect::<Option<Vec<_>>>()?;
            Some(OrderBy {
                kind: OrderByKind::Expressions(exprs),
                interpolate: ob.interpolate.clone(),
            })
        }
        None => None,
    };

    let from = TableWithJoins {
        relation: plain_table(dim_table),
        joins: vec![Join { relation: from.relation.clone(), join_operator, ..join.clone() }],
    };
    let select = Select { from: vec![from], projection, selection, ..select.as_ref().clone() };
    Some(Query { body: Box::new(SetExpr::Select(Box::new(select))), order_by, ..query.clone() })
}

/// For a passthrough subquery over a single plain table, returns the table
/// name and a map from lowercase output column name (alias, or the column
/// itself when unaliased) to the real column. Any computed column, join,
/// wildcard or duplicate output name returns `None`.
fn dim_subquery_columns(sub: &Query) -> Option<(ObjectName, HashMap<String, Ident>)> {
    util::passthrough_subquery(sub)?;
    let SetExpr::Select(s) = sub.body.as_ref() else { return None };
    // Anything that filters, samples or redirects the dim rows would be lost
    // once the subquery is replaced by the plain table.
    if s.prewhere.is_some()
        || s.top.is_some()
        || s.qualify.is_some()
        || !s.lateral_views.is_empty()
        || sub.settings.is_some()
    {
        return None;
    }
    let [from] = s.from.as_slice() else { return None };
    if !from.joins.is_empty() {
        return None;
    }
    let TableFactor::Table { args: None, sample: None, .. } = &from.relation else {
        return None;
    };
    let (table, table_ref) = util::table_name_and_ref(&from.relation)?;

    let mut cols = HashMap::new();
    for item in &s.projection {
        let (expr, alias) = item_col(item)?;
        let (t, c) = util::qualified_col(expr)?;
        if !util::ident_matches(&t, &table_ref) {
            return None;
        }
        let key = alias.as_ref().unwrap_or(&c).value.to_lowercase();
        if cols.insert(key, c).is_some() {
            return None;
        }
    }
    Some((table, cols))
}

fn plain_table(name: ObjectName) -> TableFactor {
    TableFactor::Table {
        name,
        alias: None,
        args: None,
        with_hints: vec![],
        version: None,
        partitions: vec![],
        with_ordinality: false,
        index_hints: vec![],
        json_path: None,
        sample: None,
    }
}

// ── Match record ──────────────────────────────────────────────────────────────

struct Match {
    dim_table: ObjectName,
    dim_ref: String,
    join_ref: String,
    pk_col: Ident,
    fk_col: Ident,
    name_col: Ident,
    id_alias: Option<Ident>,
    name_alias: Option<Ident>,
    dim_predicates: Vec<Expr>,
}

// ── Core matching ─────────────────────────────────────────────────────────────

fn extract_match(select: &Select, fk_map: &ForeignKeyMap) -> Option<Match> {
    // Exactly one FROM table with exactly one JOIN.
    let [from] = select.from.as_slice() else { return None };
    let [join] = from.joins.as_slice() else { return None };

    let (dim_table, dim_ref) = util::table_name_and_ref(&from.relation)?;
    let join_ref = join_alias(join)?;

    // Equi-join: dim.pk = join.fk  (either column order accepted).
    let (pk_col, fk_col) = equi_join(join, &dim_ref, &join_ref)?;

    // Exactly 2 SELECT columns: id + name, both from the dim table.
    // The join-side FK column equals the dim PK via the equi-join and is
    // also accepted; it is replaced with the dim PK in the output.
    let (id_alias, name_col, name_alias) =
        id_and_name(&select.projection, &dim_ref, &join_ref, &pk_col, &fk_col)?;

    // WHERE: keep dim-only predicates, translate or drop join-only predicates,
    // bail if any predicate touches both sides simultaneously.
    let dim_predicates =
        split_where(select.selection.as_ref(), &dim_ref, &join_ref, &dim_table, fk_map, join)?;

    Some(Match {
        dim_table,
        dim_ref,
        join_ref,
        pk_col,
        fk_col,
        name_col,
        id_alias,
        name_alias,
        dim_predicates,
    })
}

// ── JOIN helpers ──────────────────────────────────────────────────────────────

/// Effective reference name for the join side (alias or last name component).
fn join_alias(join: &Join) -> Option<String> {
    match &join.relation {
        TableFactor::Table { name, alias, .. } => Some(match alias {
            Some(TableAlias { name: a, columns, .. }) if columns.is_empty() => a.value.clone(),
            None => name.0.last()?.as_ident()?.value.clone(),
            _ => return None,
        }),
        TableFactor::Derived { alias: Some(TableAlias { name, columns, .. }), .. }
            if columns.is_empty() =>
        {
            Some(name.value.clone())
        }
        _ => None,
    }
}

/// Extract `(dim_pk, join_fk)` from the equi-join ON clause.
fn equi_join(join: &Join, dim_ref: &str, join_ref: &str) -> Option<(Ident, Ident)> {
    let on = match &join.join_operator {
        JoinOperator::Inner(JoinConstraint::On(e))
        | JoinOperator::Left(JoinConstraint::On(e))
        | JoinOperator::LeftOuter(JoinConstraint::On(e))
        | JoinOperator::RightOuter(JoinConstraint::On(e))
        | JoinOperator::FullOuter(JoinConstraint::On(e)) => e,
        _ => return None,
    };
    let (lhs, rhs) = match on {
        Expr::BinaryOp { left, op: BinaryOperator::Eq, right } => (left.as_ref(), right.as_ref()),
        _ => return None,
    };
    try_equi(lhs, rhs, dim_ref, join_ref).or_else(|| try_equi(rhs, lhs, dim_ref, join_ref))
}

fn try_equi(left: &Expr, right: &Expr, dim_ref: &str, join_ref: &str) -> Option<(Ident, Ident)> {
    let (lt, pk) = util::qualified_col(left)?;
    let (jt, fk) = util::qualified_col(right)?;
    (util::ident_matches(&lt, dim_ref) && util::ident_matches(&jt, join_ref)).then_some((pk, fk))
}

// ── SELECT helpers ────────────────────────────────────────────────────────────

/// Accepts exactly 2 columns: one id column and one non-id dim column.
///
/// The id column may be `dim_ref.pk_col` (dim PK) or `join_ref.fk_col`
/// (join-side FK, which equals the dim PK via the equi-join).
///
/// Returns `(id_alias, name_col, name_alias)`.
fn id_and_name(
    projection: &[SelectItem],
    dim_ref: &str,
    join_ref: &str,
    pk_col: &Ident,
    fk_col: &Ident,
) -> Option<(Option<Ident>, Ident, Option<Ident>)> {
    let [a, b] = projection else { return None };

    let (ea, aa) = item_col(a)?;
    let (eb, ab) = item_col(b)?;
    let (ta, ca) = util::qualified_col(ea)?;
    let (tb, cb) = util::qualified_col(eb)?;

    let is_id = |t: &Ident, c: &Ident| -> bool {
        (util::ident_matches(t, dim_ref) && c.value == pk_col.value)
            || (util::ident_matches(t, join_ref) && c.value == fk_col.value)
    };
    let is_dim_name = |t: &Ident, c: &Ident| -> bool {
        util::ident_matches(t, dim_ref) && c.value != pk_col.value
    };

    if is_id(&ta, &ca) && is_dim_name(&tb, &cb) {
        Some((aa, cb, ab))
    } else if is_id(&tb, &cb) && is_dim_name(&ta, &ca) {
        Some((ab, ca, aa))
    } else {
        None
    }
}

fn item_col(item: &SelectItem) -> Option<(&Expr, Option<Ident>)> {
    match item {
        SelectItem::ExprWithAlias { expr, alias } => Some((expr, Some(alias.clone()))),
        SelectItem::UnnamedExpr(expr) => Some((expr, None)),
        _ => None,
    }
}

// ── WHERE helpers ─────────────────────────────────────────────────────────────

/// Splits AND-joined predicates by table side:
/// - dim-only      → kept as-is
/// - join-only     → translation attempted via FK map; silently dropped on failure
/// - both          → bail (`None`): semantics would change
fn split_where(
    selection: Option<&Expr>,
    dim_ref: &str,
    join_ref: &str,
    dim_table: &ObjectName,
    fk_map: &ForeignKeyMap,
    join: &Join,
) -> Option<Vec<Expr>> {
    let Some(expr) = selection else { return Some(vec![]) };

    let mut predicates = Vec::new();
    util::collect_and_predicates(expr, &mut predicates);

    let mut kept = Vec::new();
    for pred in predicates {
        match (refs_table(pred, dim_ref), refs_table(pred, join_ref)) {
            (true, true) => return None, // cross-side predicate — bail
            (false, true) => {
                // join-only — try to translate; silently drop on failure
                if let Some(translated) =
                    try_translate_join_pred(pred, join, join_ref, dim_table, fk_map)
                {
                    kept.push(translated);
                }
            }
            _ => kept.push(pred.clone()), // dim-only or unqualified — keep
        }
    }
    Some(kept)
}

/// Try to translate a join-side equality predicate to an equivalent dim-side
/// predicate using the FK map.
///
/// Only handles `join_ref.col = <constant>` where:
/// - `col` resolves (through the join subquery) to a source column with an FK
/// - the FK target is also referenced by a column on the dim table
///
/// Returns `None` for anything that cannot be safely translated (IS NOT NULL,
/// function guards, cross-table expressions, unmapped columns, etc.).
fn try_translate_join_pred(
    pred: &Expr,
    join: &Join,
    join_ref: &str,
    dim_table: &ObjectName,
    fk_map: &ForeignKeyMap,
) -> Option<Expr> {
    let Expr::BinaryOp { left, op: BinaryOperator::Eq, right } = pred else { return None };

    // Must be join_ref.col on the left; value side must be a plain constant.
    let (tbl, col) = util::qualified_col(left)?;
    if !util::ident_matches(&tbl, join_ref) {
        return None;
    }
    // Reject if the right side references any table (not a constant).
    if contains_col_ref(right) {
        return None;
    }

    // Resolve col_alias through the join to the actual (source_table, col).
    let (source_table_str, actual_col_str) = resolve_through_join(join, &col.value)?;

    // Forward FK lookup.
    let fk_key = format!("{}.{}", source_table_str, actual_col_str);
    let fk_target = fk_map.lookup(&fk_key)?;

    // Reverse FK lookup: find the dim table column pointing to the same target.
    let dim_table_str = util::object_name_to_str(dim_table);
    let dim_col_name = fk_map.reverse_lookup_col(&dim_table_str, fk_target)?;

    // Build the rewritten predicate, preserving the original quote style.
    let dim_col = Ident { value: dim_col_name.to_string(), ..col.clone() };
    Some(Expr::BinaryOp {
        left: Box::new(util::qualified_col_expr(dim_table, &dim_col)),
        op: BinaryOperator::Eq,
        right: right.clone(),
    })
}

/// Returns true if `expr` contains any compound column reference (table.col).
fn contains_col_ref(expr: &Expr) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) => parts.len() >= 2,
        Expr::BinaryOp { left, right, .. } => contains_col_ref(left) || contains_col_ref(right),
        Expr::Nested(e) => contains_col_ref(e),
        _ => false,
    }
}

/// Resolve a join-side column alias to its actual `(source_table_str, col_name)`.
///
/// For a plain table join, the alias IS the column name on that table.
/// For a derived subquery, we walk the SELECT list to find the matching alias.
fn resolve_through_join(join: &Join, col_alias: &str) -> Option<(String, String)> {
    match &join.relation {
        TableFactor::Table { name, .. } => {
            Some((util::object_name_to_str(name), col_alias.to_string()))
        }
        TableFactor::Derived { subquery, .. } => {
            let select = match subquery.body.as_ref() {
                SetExpr::Select(s) => s.as_ref(),
                _ => return None,
            };
            for item in &select.projection {
                if let Some((alias, table_str, col_str)) = proj_alias_info(item)
                    && alias.eq_ignore_ascii_case(col_alias)
                {
                    return Some((table_str, col_str));
                }
            }
            None
        }
        _ => None,
    }
}

/// Extract `(alias, source_table_str, col_name)` from a passthrough SELECT item.
///
/// Handles both `db.table.col AS alias` and `db.table.col` (alias = col name).
fn proj_alias_info(item: &SelectItem) -> Option<(String, String, String)> {
    let (expr, alias) = match item {
        SelectItem::ExprWithAlias { expr, alias } => (expr, alias.value.clone()),
        SelectItem::UnnamedExpr(expr) => {
            // CompoundIdentifier holds Vec<Ident> directly.
            let col = match expr {
                Expr::CompoundIdentifier(parts) => parts.last()?.value.clone(),
                _ => return None,
            };
            (expr, col)
        }
        _ => return None,
    };
    let Expr::CompoundIdentifier(parts) = expr else { return None };
    if parts.len() < 2 {
        return None;
    }
    let col_str = parts.last()?.value.clone();
    let table_str = parts[..parts.len() - 1]
        .iter()
        .map(|i| i.value.to_lowercase())
        .collect::<Vec<_>>()
        .join(".");
    Some((alias, table_str, col_str))
}

fn refs_table(expr: &Expr, tref: &str) -> bool {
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
        Expr::Like { expr: e, pattern, .. } | Expr::ILike { expr: e, pattern, .. } => {
            refs_table(e, tref) || refs_table(pattern, tref)
        }
        _ => false,
    }
}

// ── Query builder ─────────────────────────────────────────────────────────────

/// Rewrite a single ORDER BY expression:
/// - `join_ref.fk_col`  → `dim_table.pk_col`  (equal by equi-join)
/// - `dim_ref.col`      → `dim_table.col`      (expand alias)
fn rewrite_order_expr(expr: &Expr, m: &Match) -> Expr {
    if let Some((tbl, col)) = util::qualified_col(expr)
        && util::ident_matches(&tbl, &m.join_ref)
        && col.value == m.fk_col.value
    {
        return util::qualified_col_expr(&m.dim_table, &m.pk_col);
    }
    util::rewrite_col_refs(expr, &m.dim_ref, &m.dim_table)
}

fn rewrite_order_by(order_by: Option<&OrderBy>, m: &Match) -> Option<OrderBy> {
    let ob = order_by?;
    let kind = match &ob.kind {
        OrderByKind::Expressions(exprs) => OrderByKind::Expressions(
            exprs
                .iter()
                .map(|e| OrderByExpr {
                    expr: rewrite_order_expr(&e.expr, m),
                    options: e.options,
                    with_fill: e.with_fill.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    };
    Some(OrderBy { kind, interpolate: ob.interpolate.clone() })
}

fn build_query(m: &Match, original: &Query) -> Query {
    let id_expr = util::qualified_col_expr(&m.dim_table, &m.pk_col);
    let name_expr = util::qualified_col_expr(&m.dim_table, &m.name_col);

    let proj = |expr: Expr, alias: &Option<Ident>| match alias {
        Some(a) => SelectItem::ExprWithAlias { expr, alias: a.clone() },
        None => SelectItem::UnnamedExpr(expr),
    };

    let from = TableWithJoins { relation: plain_table(m.dim_table.clone()), joins: vec![] };

    let selection = m
        .dim_predicates
        .iter()
        .map(|p| util::rewrite_col_refs(p, &m.dim_ref, &m.dim_table))
        .reduce(|acc, p| Expr::BinaryOp {
            left: Box::new(acc),
            op: BinaryOperator::And,
            right: Box::new(p),
        });

    let select = Select {
        select_token: AttachedToken::empty(),
        optimizer_hint: None,
        select_modifiers: None,
        distinct: None,
        top: None,
        top_before_distinct: false,
        projection: vec![
            proj(id_expr.clone(), &m.id_alias),
            proj(name_expr.clone(), &m.name_alias),
        ],
        exclude: None,
        into: None,
        from: vec![from],
        lateral_views: vec![],
        prewhere: None,
        selection,
        connect_by: vec![],
        group_by: GroupByExpr::Expressions(vec![id_expr, name_expr], vec![]),
        cluster_by: vec![],
        distribute_by: vec![],
        sort_by: vec![],
        having: None,
        named_window: vec![],
        qualify: None,
        window_before_qualify: false,
        value_table_mode: None,
        flavor: SelectFlavor::Standard,
    };

    Query {
        body: Box::new(SetExpr::Select(Box::new(select))),
        with: None,
        order_by: rewrite_order_by(original.order_by.as_ref(), m),
        limit_clause: original.limit_clause.clone(),
        fetch: original.fetch.clone(),
        locks: original.locks.clone(),
        for_clause: original.for_clause.clone(),
        settings: original.settings.clone(),
        format_clause: original.format_clause.clone(),
        pipe_operators: vec![],
    }
}
