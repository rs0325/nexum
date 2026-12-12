//! `sqlparser 0.64.0` ベースの厳密 Fail-Closed SQL 分類器。
//!
//! 100% 純読取と証明できた単一文のみ `SqlClassification::ReadOnly` を返し、
//! それ以外の DML・DDL・複文・更新 CTE・`SELECT INTO`・行ロック読取・
//! `EXPLAIN ANALYZE`・副作用関数・管理文・構文エラー・未知バリアントは
//! すべて `SqlClassification::WriteGated` に分類する。

use nexum_contracts::{DbEngineKind, SqlClassification, WriteGateReason};
use sha2::{Digest, Sha256};
use sqlparser::ast::{
    AccessExpr, BinaryOperator, CaseWhen, Cte, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArguments, GroupByExpr, InTarget, JoinConstraint, JoinOperator, JsonPath, JsonPathElem,
    ObjectName, ObjectNamePart, PivotValueSource, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, ShowStatementFilter, ShowStatementFilterPosition,
    ShowStatementOptions, Statement, Subscript, TableFactor, TableSample, TableSampleKind,
    TableVersion, TableWithJoins, UtilityOption, Value, WildcardAdditionalOptions,
    WindowFrameBound, WindowSpec, With, XmlTableColumnOption,
};
use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};

/// AST 再帰検査の最大深度（スタック枯渇・悪意ある深ネスト防御）。
const MAX_AST_DEPTH: usize = 64;

/// 読取専用として許可する SQLite `PRAGMA` 名ホワイトリスト（小文字正規化）。
const SAFE_READ_ONLY_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "database_list",
    "compile_options",
    "collation_list",
    "function_list",
    "pragma_list",
    "encoding",
    "journal_mode",
    "foreign_keys",
    "user_version",
    "schema_version",
    "page_size",
    "page_count",
];

/// 副作用・管理操作・ファイル/ネットワーク I/O を引き起こし得る関数名ブラックリスト（小文字正規化・スキーマ修飾除去後）。
const SIDE_EFFECT_FUNCTIONS: &[&str] = &[
    // PostgreSQL 管理・プロセス制御・ファイル操作・LO・シーケンス更新・設定変更・外部接続
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_write_file",
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_stat_file",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_start_backup",
    "pg_stop_backup",
    "pg_backup_start",
    "pg_backup_stop",
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_all",
    "pg_notify",
    "lo_import",
    "lo_export",
    "lo_unlink",
    "lo_put",
    "lo_create",
    "lo_from_bytea",
    "lo_open",
    "lo_write",
    "lo_truncate",
    "lo_truncate64",
    "setval",
    "nextval",
    "set_config",
    "dblink",
    "dblink_exec",
    "dblink_connect",
    "dblink_connect_u",
    "dblink_send_query",
    "query_to_xml",
    "query_to_xml_and_xmlschema",
    "table_to_xml",
    "schema_to_xml",
    "database_to_xml",
    "cursor_to_xml",
    "txid_current",
    "pg_current_xact_id",
    // MySQL / MariaDB ファイル・ロック・スリープ・システム操作
    "load_file",
    "get_lock",
    "release_lock",
    "release_all_locks",
    "sys_exec",
    "sys_eval",
    // SQLite 拡張ロード・ファイル書き出し
    "load_extension",
    "writefile",
    "edit",
    "fts3_tokenizer",
];

/// SQL 文字列の SHA-256 ダイジェスト（小文字 16 進 64 文字）を計算する。
///
/// 承認起票時と承認後実行時で SQL が改ざんされていないこと（TOCTOU 防止）を検証するために使用する。
pub fn sql_sha256(sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sql.as_bytes());
    hex::encode(hasher.finalize())
}

/// 対象 DB エンジンの方言で SQL を解析し、結果セット（行）を返す文かを AST ベースで判定する。
///
/// 文字列プレフィックス／部分一致による誤判定（コメント前置 `SELECT` や
/// `'not returning yet'` 文字列を含む `UPDATE` 等）を防ぎ、単一文の AST 構造のみで判定する。
pub fn sql_returns_rows(engine: DbEngineKind, sql: &str) -> bool {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return false;
    }

    let dialect: Box<dyn Dialect> = match engine {
        DbEngineKind::Sqlite => Box::new(SQLiteDialect {}),
        DbEngineKind::Postgres => Box::new(PostgreSqlDialect {}),
        DbEngineKind::Mysql => Box::new(MySqlDialect {}),
    };

    match Parser::parse_sql(dialect.as_ref(), trimmed) {
        Ok(stmts) if stmts.len() == 1 => match &stmts[0] {
            Statement::Query(_)
            | Statement::ShowTables { .. }
            | Statement::ShowColumns { .. }
            | Statement::ShowCreate { .. }
            | Statement::ShowVariable { .. }
            | Statement::ShowVariables { .. }
            | Statement::ShowDatabases { .. }
            | Statement::ShowSchemas { .. }
            | Statement::ShowCollation { .. }
            | Statement::ShowFunctions { .. }
            | Statement::ShowStatus { .. }
            | Statement::ShowViews { .. }
            | Statement::ShowCatalogs { .. }
            | Statement::ShowProcessList { .. }
            | Statement::ShowCharset(_)
            | Statement::ShowObjects(_)
            | Statement::ExplainTable { .. }
            | Statement::Explain { .. }
            | Statement::Pragma { .. } => true,
            Statement::Insert(ins) => ins.returning.is_some(),
            Statement::Update(upd) => upd.returning.is_some(),
            Statement::Delete(del) => del.returning.is_some(),
            _ => false,
        },
        Ok(_) => false,
        Err(_) => {
            engine == DbEngineKind::Sqlite
                && matches!(
                    classify_sqlite_pragma_tokens(dialect.as_ref(), trimmed),
                    Some(SqlClassification::ReadOnly { .. })
                )
        }
    }
}

/// 対象 DB エンジンの方言で SQL を解析し、Fail-Closed 方針で `ReadOnly` / `WriteGated` を判定する。
pub fn classify_sql(engine: DbEngineKind, sql: &str) -> SqlClassification {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return SqlClassification::WriteGated {
            reason: WriteGateReason::ParseFailed,
            statement_kinds: Vec::new(),
        };
    }

    let dialect: Box<dyn Dialect> = match engine {
        DbEngineKind::Sqlite => Box::new(SQLiteDialect {}),
        DbEngineKind::Postgres => Box::new(PostgreSqlDialect {}),
        DbEngineKind::Mysql => Box::new(MySqlDialect {}),
    };

    let statements = match Parser::parse_sql(dialect.as_ref(), trimmed) {
        Ok(stmts) => stmts,
        Err(_) => {
            if engine == DbEngineKind::Sqlite
                && let Some(pragma_cls) = classify_sqlite_pragma_tokens(dialect.as_ref(), trimmed)
            {
                return pragma_cls;
            }
            if has_select_into_outfile_tokens(dialect.as_ref(), trimmed) {
                return SqlClassification::WriteGated {
                    reason: WriteGateReason::SelectInto,
                    statement_kinds: vec!["SELECT".to_owned()],
                };
            }
            return SqlClassification::WriteGated {
                reason: WriteGateReason::ParseFailed,
                statement_kinds: Vec::new(),
            };
        }
    };

    if statements.is_empty() {
        return SqlClassification::WriteGated {
            reason: WriteGateReason::ParseFailed,
            statement_kinds: Vec::new(),
        };
    }

    if statements.len() > 1 {
        let kinds = statements.iter().map(statement_kind_name).collect();
        return SqlClassification::WriteGated {
            reason: WriteGateReason::MultiStatement,
            statement_kinds: kinds,
        };
    }

    classify_statement(&statements[0], 0)
}

fn classify_statement(stmt: &Statement, depth: usize) -> SqlClassification {
    if depth > MAX_AST_DEPTH {
        return SqlClassification::WriteGated {
            reason: WriteGateReason::ParseFailed,
            statement_kinds: vec![statement_kind_name(stmt)],
        };
    }

    match stmt {
        Statement::Query(query) => match inspect_query(query, false, depth + 1) {
            Ok(()) => SqlClassification::ReadOnly {
                statement_kind: query_kind_name(query).to_owned(),
            },
            Err(reason) => SqlClassification::WriteGated {
                reason,
                statement_kinds: vec![query_kind_name(query).to_owned()],
            },
        },

        // 純粋なメタデータ参照文（SHOW / DESCRIBE）: WHERE フィルタや ObjectName を再帰検査
        Statement::ShowTables { show_options, .. }
        | Statement::ShowColumns { show_options, .. }
        | Statement::ShowDatabases { show_options, .. }
        | Statement::ShowSchemas { show_options, .. }
        | Statement::ShowViews { show_options, .. } => {
            match inspect_show_options(show_options, depth + 1) {
                Ok(()) => SqlClassification::ReadOnly {
                    statement_kind: statement_kind_name(stmt),
                },
                Err(reason) => SqlClassification::WriteGated {
                    reason,
                    statement_kinds: vec![statement_kind_name(stmt)],
                },
            }
        }
        Statement::ShowVariables { filter, .. }
        | Statement::ShowStatus { filter, .. }
        | Statement::ShowCollation { filter }
        | Statement::ShowFunctions { filter } => {
            match inspect_show_filter(filter.as_ref(), depth + 1) {
                Ok(()) => SqlClassification::ReadOnly {
                    statement_kind: statement_kind_name(stmt),
                },
                Err(reason) => SqlClassification::WriteGated {
                    reason,
                    statement_kinds: vec![statement_kind_name(stmt)],
                },
            }
        }
        Statement::ShowCreate { obj_name, .. } => match inspect_object_name(obj_name, depth + 1) {
            Ok(()) => SqlClassification::ReadOnly {
                statement_kind: statement_kind_name(stmt),
            },
            Err(reason) => SqlClassification::WriteGated {
                reason,
                statement_kinds: vec![statement_kind_name(stmt)],
            },
        },
        Statement::ExplainTable { table_name, .. } => {
            match inspect_object_name(table_name, depth + 1) {
                Ok(()) => SqlClassification::ReadOnly {
                    statement_kind: statement_kind_name(stmt),
                },
                Err(reason) => SqlClassification::WriteGated {
                    reason,
                    statement_kinds: vec![statement_kind_name(stmt)],
                },
            }
        }
        Statement::ShowVariable { .. } => SqlClassification::ReadOnly {
            statement_kind: statement_kind_name(stmt),
        },

        // SQLite PRAGMA: 代入なし（`is_eq == false`）かつホワイトリスト名のみ許可
        Statement::Pragma { name, value, is_eq } => {
            if let Err(reason) = inspect_object_name(name, depth + 1) {
                return SqlClassification::WriteGated {
                    reason,
                    statement_kinds: vec!["PRAGMA".to_owned()],
                };
            }
            classify_pragma(name, value.as_ref().map(|v| &**v), *is_eq)
        }

        // EXPLAIN: `effective_analyze == false`・オプション引数が安全・内部文が再帰的に ReadOnly の場合のみ許可
        Statement::Explain {
            analyze,
            options,
            statement,
            ..
        } => {
            let effective_analyze = explain_has_analyze(*analyze, options.as_deref());
            let prefix = if effective_analyze {
                "EXPLAIN ANALYZE".to_owned()
            } else {
                "EXPLAIN".to_owned()
            };

            if let Some(opts) = options {
                for opt in opts {
                    if let Some(arg) = &opt.arg
                        && let Err(reason) = inspect_expr(arg, depth + 1)
                    {
                        return SqlClassification::WriteGated {
                            reason,
                            statement_kinds: vec![prefix],
                        };
                    }
                }
            }

            let inner = classify_statement(statement, depth + 1);
            match inner {
                SqlClassification::ReadOnly { .. } => {
                    if effective_analyze {
                        SqlClassification::WriteGated {
                            reason: WriteGateReason::AdministrativeOrSideEffect,
                            statement_kinds: vec!["EXPLAIN ANALYZE".to_owned()],
                        }
                    } else {
                        SqlClassification::ReadOnly {
                            statement_kind: "EXPLAIN".to_owned(),
                        }
                    }
                }
                SqlClassification::WriteGated {
                    reason,
                    mut statement_kinds,
                } => {
                    if !statement_kinds.contains(&prefix) {
                        statement_kinds.insert(0, prefix);
                    }
                    SqlClassification::WriteGated {
                        reason,
                        statement_kinds,
                    }
                }
            }
        }

        // 更新系 DML
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge { .. } => SqlClassification::WriteGated {
            reason: WriteGateReason::MutatingDml,
            statement_kinds: vec![statement_kind_name(stmt)],
        },

        // DDL / 権限変更
        Statement::CreateTable(_)
        | Statement::CreateView { .. }
        | Statement::CreateIndex(_)
        | Statement::CreateSchema { .. }
        | Statement::CreateDatabase { .. }
        | Statement::CreateFunction(_)
        | Statement::CreateProcedure { .. }
        | Statement::CreateTrigger(_)
        | Statement::CreateType { .. }
        | Statement::CreateSequence { .. }
        | Statement::CreateRole { .. }
        | Statement::CreateVirtualTable { .. }
        | Statement::CreateExtension { .. }
        | Statement::CreateMacro { .. }
        | Statement::AlterTable { .. }
        | Statement::AlterIndex { .. }
        | Statement::AlterView { .. }
        | Statement::AlterRole { .. }
        | Statement::Drop { .. }
        | Statement::DropFunction { .. }
        | Statement::DropProcedure { .. }
        | Statement::DropTrigger { .. }
        | Statement::Truncate { .. }
        | Statement::Grant { .. }
        | Statement::Revoke { .. }
        | Statement::Comment { .. }
        | Statement::RenameTable(_) => SqlClassification::WriteGated {
            reason: WriteGateReason::DdlStatement,
            statement_kinds: vec![statement_kind_name(stmt)],
        },

        // トランザクション・セッション・管理・ファイル操作文
        Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::Set(_)
        | Statement::Copy { .. }
        | Statement::CopyIntoSnowflake { .. }
        | Statement::AttachDatabase { .. }
        | Statement::AttachDuckDBDatabase { .. }
        | Statement::DetachDuckDBDatabase { .. }
        | Statement::Vacuum(_)
        | Statement::Call(_)
        | Statement::Execute { .. }
        | Statement::Prepare { .. }
        | Statement::Deallocate { .. }
        | Statement::LockTables { .. }
        | Statement::UnlockTables
        | Statement::Analyze { .. }
        | Statement::Flush { .. }
        | Statement::Kill { .. }
        | Statement::Use(_)
        | Statement::LoadData { .. }
        | Statement::Discard { .. }
        | Statement::Close { .. }
        | Statement::Fetch { .. }
        | Statement::Declare { .. }
        | Statement::LISTEN { .. }
        | Statement::NOTIFY { .. }
        | Statement::UNLISTEN { .. }
        | Statement::Install { .. }
        | Statement::Load { .. } => SqlClassification::WriteGated {
            reason: WriteGateReason::AdministrativeOrSideEffect,
            statement_kinds: vec![statement_kind_name(stmt)],
        },

        // 未知の Statement バリアントは Fail-Closed
        _ => SqlClassification::WriteGated {
            reason: WriteGateReason::ParseFailed,
            statement_kinds: vec![statement_kind_name(stmt)],
        },
    }
}

fn classify_pragma(name: &ObjectName, value: Option<&Value>, is_eq: bool) -> SqlClassification {
    let pragma_name = normalize_object_tail(name);
    if is_eq {
        return SqlClassification::WriteGated {
            reason: WriteGateReason::AdministrativeOrSideEffect,
            statement_kinds: vec!["PRAGMA".to_owned()],
        };
    }

    // 読取専用ホワイトリストに一致する場合のみ許可。
    // `PRAGMA table_info('users')` のように引数付き関数形式の読取 PRAGMA は
    // `is_eq == false` かつ `value == Some(...)` になるため、代入ではない場合のみ許可する。
    // ただし `PRAGMA journal_mode(WAL)` のように設定変更にも使われ得るものは、
    // 引数なし (`value.is_none()`) のみ許可する。
    let takes_target_arg = matches!(
        pragma_name.as_str(),
        "table_info"
            | "table_xinfo"
            | "index_list"
            | "index_info"
            | "index_xinfo"
            | "foreign_key_list"
            | "table_list"
    );

    if SAFE_READ_ONLY_PRAGMAS.contains(&pragma_name.as_str())
        && (value.is_none() || takes_target_arg)
    {
        SqlClassification::ReadOnly {
            statement_kind: "PRAGMA".to_owned(),
        }
    } else {
        SqlClassification::WriteGated {
            reason: WriteGateReason::AdministrativeOrSideEffect,
            statement_kinds: vec!["PRAGMA".to_owned()],
        }
    }
}

fn explain_has_analyze(analyze: bool, options: Option<&[UtilityOption]>) -> bool {
    if analyze {
        return true;
    }
    let Some(opts) = options else {
        return false;
    };
    opts.iter().any(|opt| {
        (opt.name.value.eq_ignore_ascii_case("analyze")
            || opt.name.value.eq_ignore_ascii_case("analyse"))
            && !is_explicit_false_option_arg(opt.arg.as_ref())
    })
}

fn is_explicit_false_option_arg(arg: Option<&Expr>) -> bool {
    match arg {
        None => false,
        Some(Expr::Value(val)) => match &val.value {
            Value::Boolean(false) => true,
            Value::Number(num, _) => num == "0",
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => {
                s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off") || s == "0"
            }
            _ => false,
        },
        Some(Expr::Identifier(ident)) => {
            ident.value.eq_ignore_ascii_case("false")
                || ident.value.eq_ignore_ascii_case("off")
                || ident.value == "0"
        }
        _ => false,
    }
}

fn inspect_show_filter(
    filter: Option<&ShowStatementFilter>,
    depth: usize,
) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    match filter {
        Some(ShowStatementFilter::Where(expr)) => inspect_expr(expr, depth + 1),
        Some(
            ShowStatementFilter::Like(_)
            | ShowStatementFilter::ILike(_)
            | ShowStatementFilter::NoKeyword(_),
        )
        | None => Ok(()),
    }
}

fn inspect_show_options(opts: &ShowStatementOptions, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    if let Some(limit) = &opts.limit {
        inspect_expr(limit, depth + 1)?;
    }
    if let Some(pos) = &opts.filter_position {
        match pos {
            ShowStatementFilterPosition::Infix(filter)
            | ShowStatementFilterPosition::Suffix(filter) => {
                inspect_show_filter(Some(filter), depth + 1)?;
            }
        }
    }
    Ok(())
}

fn inspect_object_name(name: &ObjectName, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(_) => {}
            ObjectNamePart::Function(func) => {
                let fn_name = func.name.value.to_ascii_lowercase();
                if is_side_effect_function(&fn_name) {
                    return Err(WriteGateReason::AdministrativeOrSideEffect);
                }
                for arg in &func.args {
                    inspect_function_arg(arg, depth + 1)?;
                }
                // 動的識別子生成関数を含む ObjectNamePart::Function は Fail-Closed とする
                return Err(WriteGateReason::ParseFailed);
            }
        }
    }
    Ok(())
}

fn inspect_wildcard_options(
    opts: &WildcardAdditionalOptions,
    depth: usize,
) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    if let Some(replace) = &opts.opt_replace {
        for item in &replace.items {
            inspect_expr(&item.expr, depth + 1)?;
        }
    }
    Ok(())
}

fn inspect_window_spec(spec: &WindowSpec, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    for expr in &spec.partition_by {
        inspect_expr(expr, depth + 1)?;
    }
    for ob in &spec.order_by {
        inspect_expr(&ob.expr, depth + 1)?;
    }
    if let Some(frame) = &spec.window_frame {
        inspect_window_frame_bound(&frame.start_bound, depth + 1)?;
        if let Some(end_bound) = &frame.end_bound {
            inspect_window_frame_bound(end_bound, depth + 1)?;
        }
    }
    Ok(())
}

fn inspect_window_frame_bound(
    bound: &WindowFrameBound,
    depth: usize,
) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    match bound {
        WindowFrameBound::CurrentRow
        | WindowFrameBound::Preceding(None)
        | WindowFrameBound::Following(None) => Ok(()),
        WindowFrameBound::Preceding(Some(expr)) | WindowFrameBound::Following(Some(expr)) => {
            inspect_expr(expr, depth + 1)
        }
    }
}

fn inspect_json_path(path: &JsonPath, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    for elem in &path.path {
        if let JsonPathElem::Bracket { key } = elem {
            inspect_expr(key, depth + 1)?;
        }
    }
    Ok(())
}

fn inspect_table_sample_kind(
    sample: &TableSampleKind,
    depth: usize,
) -> Result<(), WriteGateReason> {
    match sample {
        TableSampleKind::BeforeTableAlias(ts) | TableSampleKind::AfterTableAlias(ts) => {
            inspect_table_sample(ts, depth + 1)
        }
    }
}

fn inspect_table_sample(sample: &TableSample, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    if let Some(qty) = &sample.quantity {
        inspect_expr(&qty.value, depth + 1)?;
    }
    if let Some(bucket) = &sample.bucket
        && let Some(on_expr) = &bucket.on
    {
        inspect_expr(on_expr, depth + 1)?;
    }
    if let Some(offset) = &sample.offset {
        inspect_expr(offset, depth + 1)?;
    }
    Ok(())
}

fn inspect_table_version(version: &TableVersion, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    match version {
        TableVersion::ForSystemTimeAsOf(expr)
        | TableVersion::TimestampAsOf(expr)
        | TableVersion::VersionAsOf(expr)
        | TableVersion::Function(expr) => inspect_expr(expr, depth + 1),
        TableVersion::Changes { changes, at, end } => {
            inspect_expr(changes, depth + 1)?;
            inspect_expr(at, depth + 1)?;
            if let Some(end_expr) = end {
                inspect_expr(end_expr, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn inspect_query(query: &Query, in_cte: bool, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }

    // 未対応の Query 拡張（pipe_operators / settings）は Fail-Closed
    if !query.pipe_operators.is_empty() || query.settings.is_some() {
        return Err(WriteGateReason::ParseFailed);
    }

    // 行ロック読取 (`FOR UPDATE` / `FOR SHARE` / `FOR NO KEY UPDATE` / `FOR KEY SHARE`) を拒否
    if !query.locks.is_empty() {
        return Err(WriteGateReason::LockingRead);
    }

    // CTE 再帰検査
    if let Some(with) = &query.with {
        inspect_with(with, depth + 1)?;
    }

    // 本体 SetExpr 再帰検査
    inspect_set_expr(&query.body, in_cte, depth + 1)?;

    // ORDER BY 式検査
    if let Some(order_by) = &query.order_by
        && let sqlparser::ast::OrderByKind::Expressions(exprs) = &order_by.kind
    {
        for ob in exprs {
            inspect_expr(&ob.expr, depth + 1)?;
        }
    }

    // LIMIT / OFFSET 式検査
    if let Some(limit_clause) = &query.limit_clause {
        match limit_clause {
            sqlparser::ast::LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            } => {
                if let Some(expr) = limit {
                    inspect_expr(expr, depth + 1)?;
                }
                if let Some(off) = offset {
                    inspect_expr(&off.value, depth + 1)?;
                }
                for expr in limit_by {
                    inspect_expr(expr, depth + 1)?;
                }
            }
            sqlparser::ast::LimitClause::OffsetCommaLimit { offset, limit } => {
                inspect_expr(offset, depth + 1)?;
                inspect_expr(limit, depth + 1)?;
            }
        }
    }

    if let Some(fetch) = &query.fetch
        && let Some(qty) = &fetch.quantity
    {
        inspect_expr(qty, depth + 1)?;
    }

    Ok(())
}

fn inspect_with(with: &With, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    for cte in &with.cte_tables {
        inspect_cte(cte, depth + 1)?;
    }
    Ok(())
}

fn inspect_cte(cte: &Cte, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    inspect_query(&cte.query, true, depth + 1)
}

fn inspect_set_expr(set_expr: &SetExpr, in_cte: bool, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }

    match set_expr {
        SetExpr::Select(select) => inspect_select(select, depth + 1),
        SetExpr::Query(query) => inspect_query(query, in_cte, depth + 1),
        SetExpr::SetOperation { left, right, .. } => {
            inspect_set_expr(left, in_cte, depth + 1)?;
            inspect_set_expr(right, in_cte, depth + 1)
        }
        SetExpr::Values(values) => {
            for row in &values.rows {
                for expr in &row.content {
                    inspect_expr(expr, depth + 1)?;
                }
            }
            Ok(())
        }
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => {
            if in_cte {
                Err(WriteGateReason::CteWithMutation)
            } else {
                Err(WriteGateReason::MutatingDml)
            }
        }
        SetExpr::Table(_) => Ok(()),
    }
}

fn inspect_select(select: &Select, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }

    // `SELECT ... INTO ...` を拒否
    if select.into.is_some() {
        return Err(WriteGateReason::SelectInto);
    }

    // TOP 式
    if let Some(top) = &select.top
        && let Some(sqlparser::ast::TopQuantity::Expr(expr)) = &top.quantity
    {
        inspect_expr(expr, depth + 1)?;
    }

    // DISTINCT ON 式
    if let Some(sqlparser::ast::Distinct::On(exprs)) = &select.distinct {
        for expr in exprs {
            inspect_expr(expr, depth + 1)?;
        }
    }

    // 未対応の CONNECT BY 句は Fail-Closed
    if !select.connect_by.is_empty() {
        return Err(WriteGateReason::ParseFailed);
    }

    // Projection
    for item in &select.projection {
        match item {
            SelectItem::UnnamedExpr(expr)
            | SelectItem::ExprWithAlias { expr, .. }
            | SelectItem::ExprWithAliases { expr, .. } => {
                inspect_expr(expr, depth + 1)?;
            }
            SelectItem::QualifiedWildcard(kind, opts) => {
                match kind {
                    SelectItemQualifiedWildcardKind::ObjectName(obj) => {
                        inspect_object_name(obj, depth + 1)?;
                    }
                    SelectItemQualifiedWildcardKind::Expr(expr) => {
                        inspect_expr(expr, depth + 1)?;
                    }
                }
                inspect_wildcard_options(opts, depth + 1)?;
            }
            SelectItem::Wildcard(opts) => {
                inspect_wildcard_options(opts, depth + 1)?;
            }
        }
    }

    // FROM / JOIN
    for table in &select.from {
        inspect_table_with_joins(table, depth + 1)?;
    }

    // LATERAL VIEWS
    for lv in &select.lateral_views {
        inspect_expr(&lv.lateral_view, depth + 1)?;
    }

    // PREWHERE / WHERE
    if let Some(prewhere) = &select.prewhere {
        inspect_expr(prewhere, depth + 1)?;
    }
    if let Some(selection) = &select.selection {
        inspect_expr(selection, depth + 1)?;
    }

    // GROUP BY
    if let GroupByExpr::Expressions(exprs, _) = &select.group_by {
        for expr in exprs {
            inspect_expr(expr, depth + 1)?;
        }
    }

    // CLUSTER BY / DISTRIBUTE BY / SORT BY
    for expr in &select.cluster_by {
        inspect_expr(expr, depth + 1)?;
    }
    for expr in &select.distribute_by {
        inspect_expr(expr, depth + 1)?;
    }
    for ob in &select.sort_by {
        inspect_expr(&ob.expr, depth + 1)?;
    }

    // HAVING / QUALIFY
    if let Some(having) = &select.having {
        inspect_expr(having, depth + 1)?;
    }
    if let Some(qualify) = &select.qualify {
        inspect_expr(qualify, depth + 1)?;
    }

    // NAMED WINDOW
    for nw in &select.named_window {
        if let sqlparser::ast::NamedWindowExpr::WindowSpec(spec) = &nw.1 {
            inspect_window_spec(spec, depth + 1)?;
        }
    }

    Ok(())
}

fn inspect_table_with_joins(twj: &TableWithJoins, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    inspect_table_factor(&twj.relation, depth + 1)?;
    for join in &twj.joins {
        inspect_table_factor(&join.relation, depth + 1)?;
        let constraint = match &join.join_operator {
            JoinOperator::Join(c)
            | JoinOperator::Inner(c)
            | JoinOperator::Left(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::Right(c)
            | JoinOperator::RightOuter(c)
            | JoinOperator::FullOuter(c)
            | JoinOperator::Semi(c)
            | JoinOperator::LeftSemi(c)
            | JoinOperator::RightSemi(c)
            | JoinOperator::Anti(c)
            | JoinOperator::LeftAnti(c)
            | JoinOperator::RightAnti(c)
            | JoinOperator::StraightJoin(c) => Some(c),
            JoinOperator::CrossJoin(_)
            | JoinOperator::CrossApply
            | JoinOperator::OuterApply
            | JoinOperator::ArrayJoin
            | JoinOperator::LeftArrayJoin
            | JoinOperator::InnerArrayJoin => None,
            JoinOperator::AsOf {
                match_condition,
                constraint,
            } => {
                inspect_expr(match_condition, depth + 1)?;
                Some(constraint)
            }
        };
        if let Some(JoinConstraint::On(expr)) = constraint {
            inspect_expr(expr, depth + 1)?;
        }
    }
    Ok(())
}

fn inspect_table_factor(tf: &TableFactor, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }
    match tf {
        TableFactor::Table {
            name,
            args,
            with_hints,
            version,
            json_path,
            sample,
            ..
        } => {
            inspect_object_name(name, depth + 1)?;
            if let Some(table_args) = args {
                // テーブル値関数呼び出し: 関数名と引数を検査
                let fn_name = normalize_object_tail(name);
                if is_side_effect_function(&fn_name) {
                    return Err(WriteGateReason::AdministrativeOrSideEffect);
                }
                for arg in &table_args.args {
                    inspect_function_arg(arg, depth + 1)?;
                }
            }
            for hint in with_hints {
                inspect_expr(hint, depth + 1)?;
            }
            if let Some(ver) = version {
                inspect_table_version(ver, depth + 1)?;
            }
            if let Some(jp) = json_path {
                inspect_json_path(jp, depth + 1)?;
            }
            if let Some(ts) = sample {
                inspect_table_sample_kind(ts, depth + 1)?;
            }
            Ok(())
        }
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            inspect_query(subquery, false, depth + 1)?;
            if let Some(ts) = sample {
                inspect_table_sample_kind(ts, depth + 1)?;
            }
            Ok(())
        }
        TableFactor::TableFunction { expr, .. } => inspect_expr(expr, depth + 1),
        TableFactor::Function { name, args, .. } => {
            inspect_object_name(name, depth + 1)?;
            let fn_name = normalize_object_tail(name);
            if is_side_effect_function(&fn_name) {
                return Err(WriteGateReason::AdministrativeOrSideEffect);
            }
            for arg in args {
                inspect_function_arg(arg, depth + 1)?;
            }
            Ok(())
        }
        TableFactor::UNNEST { array_exprs, .. } => {
            for expr in array_exprs {
                inspect_expr(expr, depth + 1)?;
            }
            Ok(())
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => inspect_table_with_joins(table_with_joins, depth + 1),
        TableFactor::Pivot {
            table,
            aggregate_functions,
            value_column,
            value_source,
            default_on_null,
            ..
        } => {
            inspect_table_factor(table, depth + 1)?;
            for agg in aggregate_functions {
                inspect_expr(&agg.expr, depth + 1)?;
            }
            for col in value_column {
                inspect_expr(col, depth + 1)?;
            }
            match value_source {
                PivotValueSource::List(values) => {
                    for val in values {
                        inspect_expr(&val.expr, depth + 1)?;
                    }
                }
                PivotValueSource::Any(order_by) => {
                    for ob in order_by {
                        inspect_expr(&ob.expr, depth + 1)?;
                    }
                }
                PivotValueSource::Subquery(subquery) => {
                    inspect_query(subquery, false, depth + 1)?;
                }
            }
            if let Some(def) = default_on_null {
                inspect_expr(def, depth + 1)?;
            }
            Ok(())
        }
        TableFactor::Unpivot {
            table,
            value,
            columns,
            ..
        } => {
            inspect_table_factor(table, depth + 1)?;
            inspect_expr(value, depth + 1)?;
            for col in columns {
                inspect_expr(&col.expr, depth + 1)?;
            }
            Ok(())
        }
        TableFactor::UnpivotExpr { expression, .. } => inspect_expr(expression, depth + 1),
        TableFactor::JsonTable { json_expr, .. } => inspect_expr(json_expr, depth + 1),
        TableFactor::OpenJsonTable { json_expr, .. } => inspect_expr(json_expr, depth + 1),
        TableFactor::XmlTable {
            namespaces,
            row_expression,
            passing,
            columns,
            ..
        } => {
            for ns in namespaces {
                inspect_expr(&ns.uri, depth + 1)?;
            }
            inspect_expr(row_expression, depth + 1)?;
            for arg in &passing.arguments {
                inspect_expr(&arg.expr, depth + 1)?;
            }
            for col in columns {
                if let XmlTableColumnOption::NamedInfo { path, default, .. } = &col.option {
                    if let Some(p) = path {
                        inspect_expr(p, depth + 1)?;
                    }
                    if let Some(d) = default {
                        inspect_expr(d, depth + 1)?;
                    }
                }
            }
            Ok(())
        }
        // 未対応の TableFactor バリアントは Fail-Closed
        TableFactor::MatchRecognize { .. } | TableFactor::SemanticView { .. } => {
            Err(WriteGateReason::ParseFailed)
        }
    }
}

fn inspect_function(func: &Function, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }

    inspect_object_name(&func.name, depth + 1)?;
    let fn_name = normalize_object_tail(&func.name);
    if is_side_effect_function(&fn_name) {
        return Err(WriteGateReason::AdministrativeOrSideEffect);
    }

    match &func.args {
        FunctionArguments::None => {}
        FunctionArguments::Subquery(q) => inspect_query(q, false, depth + 1)?,
        FunctionArguments::List(arg_list) => {
            for arg in &arg_list.args {
                inspect_function_arg(arg, depth + 1)?;
            }
            for clause in &arg_list.clauses {
                match clause {
                    sqlparser::ast::FunctionArgumentClause::OrderBy(obs) => {
                        for ob in obs {
                            inspect_expr(&ob.expr, depth + 1)?;
                        }
                    }
                    sqlparser::ast::FunctionArgumentClause::Limit(expr) => {
                        inspect_expr(expr, depth + 1)?;
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(filter) = &func.filter {
        inspect_expr(filter, depth + 1)?;
    }

    if let Some(sqlparser::ast::WindowType::WindowSpec(spec)) = &func.over {
        inspect_window_spec(spec, depth + 1)?;
    }

    for ob in &func.within_group {
        inspect_expr(&ob.expr, depth + 1)?;
    }

    Ok(())
}

fn inspect_function_arg(arg: &FunctionArg, depth: usize) -> Result<(), WriteGateReason> {
    let arg_expr = match arg {
        FunctionArg::Named { arg, .. }
        | FunctionArg::ExprNamed { arg, .. }
        | FunctionArg::Unnamed(arg) => arg,
    };
    if let FunctionArg::ExprNamed { name, .. } = arg {
        inspect_expr(name, depth + 1)?;
    }
    match arg_expr {
        FunctionArgExpr::Expr(expr) => inspect_expr(expr, depth + 1),
        FunctionArgExpr::QualifiedWildcard(obj) => inspect_object_name(obj, depth + 1),
        FunctionArgExpr::Wildcard => Ok(()),
        FunctionArgExpr::WildcardWithOptions(opts) => inspect_wildcard_options(opts, depth + 1),
    }
}

fn inspect_expr(expr: &Expr, depth: usize) -> Result<(), WriteGateReason> {
    if depth > MAX_AST_DEPTH {
        return Err(WriteGateReason::ParseFailed);
    }

    match expr {
        Expr::Function(func) => inspect_function(func, depth + 1),
        Expr::Subquery(query) => inspect_query(query, false, depth + 1),
        Expr::Exists { subquery, .. } => inspect_query(subquery, false, depth + 1),
        Expr::In { expr, target, .. } => {
            inspect_expr(expr, depth + 1)?;
            match target {
                InTarget::List(list) => {
                    for item in list {
                        inspect_expr(item, depth + 1)?;
                    }
                    Ok(())
                }
                InTarget::Subquery(subquery) => inspect_query(subquery, false, depth + 1),
                InTarget::Unnest(array_expr) => inspect_expr(array_expr, depth + 1),
                InTarget::Table { name, args } => {
                    inspect_object_name(name, depth + 1)?;
                    if let Some(table_args) = args {
                        let fn_name = normalize_object_tail(name);
                        if is_side_effect_function(&fn_name) {
                            return Err(WriteGateReason::AdministrativeOrSideEffect);
                        }
                        for arg in table_args {
                            inspect_function_arg(arg, depth + 1)?;
                        }
                    }
                    Ok(())
                }
            }
        }
        Expr::BinaryOp { left, op, right } => {
            let _ = op as &BinaryOperator;
            inspect_expr(left, depth + 1)?;
            inspect_expr(right, depth + 1)
        }
        Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
            inspect_expr(left, depth + 1)?;
            inspect_expr(right, depth + 1)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            inspect_expr(expr, depth + 1)?;
            inspect_expr(low, depth + 1)?;
            inspect_expr(high, depth + 1)
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(op) = operand {
                inspect_expr(op, depth + 1)?;
            }
            for CaseWhen { condition, result } in conditions {
                inspect_expr(condition, depth + 1)?;
                inspect_expr(result, depth + 1)?;
            }
            if let Some(el) = else_result {
                inspect_expr(el, depth + 1)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape_char,
            ..
        }
        | Expr::ILike {
            expr,
            pattern,
            escape_char,
            ..
        }
        | Expr::SimilarTo {
            expr,
            pattern,
            escape_char,
            ..
        } => {
            inspect_expr(expr, depth + 1)?;
            inspect_expr(pattern, depth + 1)?;
            if let Some(esc) = escape_char {
                inspect_expr(esc, depth + 1)?;
            }
            Ok(())
        }
        Expr::RLike { expr, pattern, .. } => {
            inspect_expr(expr, depth + 1)?;
            inspect_expr(pattern, depth + 1)
        }
        Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => {
            inspect_expr(a, depth + 1)?;
            inspect_expr(b, depth + 1)
        }
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            inspect_expr(expr, depth + 1)?;
            if let Some(from) = substring_from {
                inspect_expr(from, depth + 1)?;
            }
            if let Some(for_len) = substring_for {
                inspect_expr(for_len, depth + 1)?;
            }
            Ok(())
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters,
            ..
        } => {
            inspect_expr(expr, depth + 1)?;
            if let Some(what) = trim_what {
                inspect_expr(what, depth + 1)?;
            }
            if let Some(chars) = trim_characters {
                for c in chars {
                    inspect_expr(c, depth + 1)?;
                }
            }
            Ok(())
        }
        Expr::Position { expr, r#in } => {
            inspect_expr(expr, depth + 1)?;
            inspect_expr(r#in, depth + 1)
        }
        Expr::Overlay {
            expr,
            overlay_what,
            overlay_from,
            overlay_for,
        } => {
            inspect_expr(expr, depth + 1)?;
            inspect_expr(overlay_what, depth + 1)?;
            inspect_expr(overlay_from, depth + 1)?;
            if let Some(for_len) = overlay_for {
                inspect_expr(for_len, depth + 1)?;
            }
            Ok(())
        }
        Expr::Tuple(exprs) | Expr::Array(sqlparser::ast::Array { elem: exprs, .. }) => {
            for e in exprs {
                inspect_expr(e, depth + 1)?;
            }
            Ok(())
        }
        Expr::JsonAccess { value, path } => {
            inspect_expr(value, depth + 1)?;
            inspect_json_path(path, depth + 1)
        }
        Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => {
            inspect_expr(timestamp, depth + 1)?;
            inspect_expr(time_zone, depth + 1)
        }
        Expr::Interval(interval) => inspect_expr(&interval.value, depth + 1),
        Expr::GroupingSets(groups) | Expr::Rollup(groups) | Expr::Cube(groups) => {
            for group in groups {
                for e in group {
                    inspect_expr(e, depth + 1)?;
                }
            }
            Ok(())
        }
        Expr::Struct { values, .. } => {
            for e in values {
                inspect_expr(e, depth + 1)?;
            }
            Ok(())
        }
        Expr::Named { expr, .. } => inspect_expr(expr, depth + 1),
        Expr::CompoundFieldAccess { root, access_chain } => {
            inspect_expr(root, depth + 1)?;
            for access in access_chain {
                match access {
                    AccessExpr::Dot(e) => inspect_expr(e, depth + 1)?,
                    AccessExpr::Subscript(Subscript::Index { index }) => {
                        inspect_expr(index, depth + 1)?;
                    }
                    AccessExpr::Subscript(Subscript::Slice {
                        lower_bound,
                        upper_bound,
                        stride,
                    }) => {
                        if let Some(lb) = lower_bound {
                            inspect_expr(lb, depth + 1)?;
                        }
                        if let Some(ub) = upper_bound {
                            inspect_expr(ub, depth + 1)?;
                        }
                        if let Some(st) = stride {
                            inspect_expr(st, depth + 1)?;
                        }
                    }
                }
            }
            Ok(())
        }
        Expr::Prefixed { value, .. } => inspect_expr(value, depth + 1),
        Expr::UnaryOp { expr, .. }
        | Expr::Nested(expr)
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr)
        | Expr::IsUnknown(expr)
        | Expr::IsNotUnknown(expr)
        | Expr::IsJson { expr, .. }
        | Expr::IsNormalized { expr, .. }
        | Expr::OuterJoin(expr)
        | Expr::Prior(expr)
        | Expr::Cast { expr, .. }
        | Expr::Extract { expr, .. }
        | Expr::Ceil { expr, .. }
        | Expr::Floor { expr, .. } => inspect_expr(expr, depth + 1),
        Expr::Collate { expr, collation } => {
            inspect_expr(expr, depth + 1)?;
            inspect_object_name(collation, depth + 1)
        }
        Expr::Convert {
            expr,
            charset,
            styles,
            ..
        } => {
            inspect_expr(expr, depth + 1)?;
            if let Some(cs) = charset {
                inspect_object_name(cs, depth + 1)?;
            }
            for style in styles {
                inspect_expr(style, depth + 1)?;
            }
            Ok(())
        }
        Expr::Map(map) => {
            for entry in &map.entries {
                inspect_expr(&entry.key, depth + 1)?;
                inspect_expr(&entry.value, depth + 1)?;
            }
            Ok(())
        }
        Expr::Dictionary(fields) => {
            for field in fields {
                inspect_expr(&field.value, depth + 1)?;
            }
            Ok(())
        }
        Expr::Lambda(lambda) => inspect_expr(&lambda.body, depth + 1),
        Expr::MatchAgainst { columns, .. } => {
            for col in columns {
                inspect_object_name(col, depth + 1)?;
            }
            Ok(())
        }
        Expr::MemberOf(mo) => {
            inspect_expr(&mo.value, depth + 1)?;
            inspect_expr(&mo.array, depth + 1)
        }
        Expr::QualifiedWildcard(obj_name, _) => inspect_object_name(obj_name, depth + 1),
        // リテラル・識別子・ワイルドカード等の純粋葉ノード
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::TypedString(_)
        | Expr::Wildcard(_) => Ok(()),
    }
}

/// `sqlparser 0.64.0` は `PRAGMA table_info(users)` や `PRAGMA writable_schema = ON` のような
/// 非クォート識別子／真偽キーワード引数を構文エラーとするため、SQLite の単一 PRAGMA 文を
/// トークンレベルで厳密に分類する（複文・未知形式は `None` を返し Fail-Closed）。
fn classify_sqlite_pragma_tokens(dialect: &dyn Dialect, sql: &str) -> Option<SqlClassification> {
    let tokens = Tokenizer::new(dialect, sql).tokenize().ok()?;
    let mut significant: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    if significant
        .last()
        .is_some_and(|t| matches!(t, Token::SemiColon))
    {
        significant.pop();
    }
    if significant.is_empty() || significant.iter().any(|t| matches!(t, Token::SemiColon)) {
        return None;
    }

    // 先頭が `PRAGMA` キーワードであること
    match significant.first()? {
        Token::Word(w) if w.value.eq_ignore_ascii_case("PRAGMA") => {}
        _ => return None,
    }

    // `[schema.]pragma_name` を取り出す
    let (name_idx, pragma_name) = match (significant.get(1), significant.get(2), significant.get(3))
    {
        (Some(Token::Word(_)), Some(Token::Period), Some(Token::Word(name))) => {
            (3usize, name.value.to_ascii_lowercase())
        }
        (Some(Token::Word(name)), _, _) => (1usize, name.value.to_ascii_lowercase()),
        _ => return None,
    };

    let rest = &significant[(name_idx + 1)..];
    let takes_target_arg = matches!(
        pragma_name.as_str(),
        "table_info"
            | "table_xinfo"
            | "index_list"
            | "index_info"
            | "index_xinfo"
            | "foreign_key_list"
            | "table_list"
    );

    match rest {
        // 引数なし `PRAGMA <name>`
        [] => {
            if SAFE_READ_ONLY_PRAGMAS.contains(&pragma_name.as_str()) {
                Some(SqlClassification::ReadOnly {
                    statement_kind: "PRAGMA".to_owned(),
                })
            } else {
                Some(SqlClassification::WriteGated {
                    reason: WriteGateReason::AdministrativeOrSideEffect,
                    statement_kinds: vec!["PRAGMA".to_owned()],
                })
            }
        }
        // 代入 `PRAGMA <name> = <val>` → 常に WriteGated
        [Token::Eq, ..] => Some(SqlClassification::WriteGated {
            reason: WriteGateReason::AdministrativeOrSideEffect,
            statement_kinds: vec!["PRAGMA".to_owned()],
        }),
        // 括弧引数 `PRAGMA <name>(<ident_or_string>)`
        [
            Token::LParen,
            Token::Word(_)
            | Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::Number(_, _),
            Token::RParen,
        ] => {
            if takes_target_arg {
                Some(SqlClassification::ReadOnly {
                    statement_kind: "PRAGMA".to_owned(),
                })
            } else {
                Some(SqlClassification::WriteGated {
                    reason: WriteGateReason::AdministrativeOrSideEffect,
                    statement_kinds: vec!["PRAGMA".to_owned()],
                })
            }
        }
        _ => None,
    }
}

/// MySQL `SELECT ... INTO OUTFILE '...'` / `INTO DUMPFILE '...'` を
/// `sqlparser` の構文未対応時でも `WriteGateReason::SelectInto` として検出するトークン検査。
fn has_select_into_outfile_tokens(dialect: &dyn Dialect, sql: &str) -> bool {
    let Ok(tokens) = Tokenizer::new(dialect, sql).tokenize() else {
        return false;
    };
    let significant: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    // 複文（セミコロン区切りで後続文あり）の場合は SelectInto ではなく Fail-Closed のまま
    if significant
        .iter()
        .enumerate()
        .any(|(i, t)| matches!(t, Token::SemiColon) && i + 1 < significant.len())
    {
        return false;
    }
    significant.windows(2).any(|w| {
        matches!(w[0], Token::Word(word) if word.keyword == Keyword::INTO)
            && matches!(w[1], Token::Word(word) if word.value.eq_ignore_ascii_case("OUTFILE") || word.value.eq_ignore_ascii_case("DUMPFILE"))
    })
}

fn is_side_effect_function(normalized_name: &str) -> bool {
    SIDE_EFFECT_FUNCTIONS.contains(&normalized_name)
}

fn normalize_object_tail(name: &ObjectName) -> String {
    name.0
        .last()
        .map(|part| part.to_string())
        .unwrap_or_default()
        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']' | '\''))
        .to_ascii_lowercase()
}

fn query_kind_name(query: &Query) -> &'static str {
    match query.body.as_ref() {
        SetExpr::Values(_) => "VALUES",
        _ => "SELECT",
    }
}

fn statement_kind_name(stmt: &Statement) -> String {
    match stmt {
        Statement::Query(q) => query_kind_name(q).to_owned(),
        Statement::Insert(_) => "INSERT".to_owned(),
        Statement::Update(_) => "UPDATE".to_owned(),
        Statement::Delete(_) => "DELETE".to_owned(),
        Statement::Merge { .. } => "MERGE".to_owned(),
        Statement::CreateTable(_) => "CREATE TABLE".to_owned(),
        Statement::CreateView { .. } => "CREATE VIEW".to_owned(),
        Statement::CreateIndex(_) => "CREATE INDEX".to_owned(),
        Statement::CreateSchema { .. } => "CREATE SCHEMA".to_owned(),
        Statement::CreateDatabase { .. } => "CREATE DATABASE".to_owned(),
        Statement::CreateFunction(_) => "CREATE FUNCTION".to_owned(),
        Statement::CreateProcedure { .. } => "CREATE PROCEDURE".to_owned(),
        Statement::CreateTrigger(_) => "CREATE TRIGGER".to_owned(),
        Statement::CreateType { .. } => "CREATE TYPE".to_owned(),
        Statement::CreateSequence { .. } => "CREATE SEQUENCE".to_owned(),
        Statement::CreateRole { .. } => "CREATE ROLE".to_owned(),
        Statement::CreateVirtualTable { .. } => "CREATE VIRTUAL TABLE".to_owned(),
        Statement::CreateExtension { .. } => "CREATE EXTENSION".to_owned(),
        Statement::AlterTable { .. } => "ALTER TABLE".to_owned(),
        Statement::AlterIndex { .. } => "ALTER INDEX".to_owned(),
        Statement::AlterView { .. } => "ALTER VIEW".to_owned(),
        Statement::AlterRole { .. } => "ALTER ROLE".to_owned(),
        Statement::Drop { .. } => "DROP".to_owned(),
        Statement::DropFunction { .. } => "DROP FUNCTION".to_owned(),
        Statement::DropProcedure { .. } => "DROP PROCEDURE".to_owned(),
        Statement::DropTrigger { .. } => "DROP TRIGGER".to_owned(),
        Statement::Truncate { .. } => "TRUNCATE".to_owned(),
        Statement::Grant { .. } => "GRANT".to_owned(),
        Statement::Revoke { .. } => "REVOKE".to_owned(),
        Statement::Comment { .. } => "COMMENT".to_owned(),
        Statement::RenameTable(_) => "RENAME TABLE".to_owned(),
        Statement::ShowTables { .. } => "SHOW TABLES".to_owned(),
        Statement::ShowColumns { .. } => "SHOW COLUMNS".to_owned(),
        Statement::ShowCreate { .. } => "SHOW CREATE".to_owned(),
        Statement::ShowVariable { .. } | Statement::ShowVariables { .. } => {
            "SHOW VARIABLES".to_owned()
        }
        Statement::ShowDatabases { .. } => "SHOW DATABASES".to_owned(),
        Statement::ShowSchemas { .. } => "SHOW SCHEMAS".to_owned(),
        Statement::ShowStatus { .. } => "SHOW STATUS".to_owned(),
        Statement::ShowCollation { .. } => "SHOW COLLATION".to_owned(),
        Statement::ShowFunctions { .. } => "SHOW FUNCTIONS".to_owned(),
        Statement::ShowViews { .. } => "SHOW VIEWS".to_owned(),
        Statement::ExplainTable { .. } => "DESCRIBE".to_owned(),
        Statement::Explain {
            analyze, options, ..
        } => {
            if explain_has_analyze(*analyze, options.as_deref()) {
                "EXPLAIN ANALYZE".to_owned()
            } else {
                "EXPLAIN".to_owned()
            }
        }
        Statement::Pragma { .. } => "PRAGMA".to_owned(),
        Statement::StartTransaction { .. } => "BEGIN".to_owned(),
        Statement::Commit { .. } => "COMMIT".to_owned(),
        Statement::Rollback { .. } => "ROLLBACK".to_owned(),
        Statement::Savepoint { .. } => "SAVEPOINT".to_owned(),
        Statement::ReleaseSavepoint { .. } => "RELEASE SAVEPOINT".to_owned(),
        Statement::Set(_) => "SET".to_owned(),
        Statement::Copy { .. } | Statement::CopyIntoSnowflake { .. } => "COPY".to_owned(),
        Statement::AttachDatabase { .. } | Statement::AttachDuckDBDatabase { .. } => {
            "ATTACH".to_owned()
        }
        Statement::DetachDuckDBDatabase { .. } => "DETACH".to_owned(),
        Statement::Vacuum(_) => "VACUUM".to_owned(),
        Statement::Call(_) => "CALL".to_owned(),
        Statement::Execute { .. } => "EXECUTE".to_owned(),
        Statement::Prepare { .. } => "PREPARE".to_owned(),
        Statement::Deallocate { .. } => "DEALLOCATE".to_owned(),
        Statement::LockTables { .. } => "LOCK TABLES".to_owned(),
        Statement::UnlockTables => "UNLOCK TABLES".to_owned(),
        Statement::Analyze { .. } => "ANALYZE".to_owned(),
        Statement::Flush { .. } => "FLUSH".to_owned(),
        Statement::Kill { .. } => "KILL".to_owned(),
        Statement::Use(_) => "USE".to_owned(),
        Statement::LoadData { .. } | Statement::Load { .. } => "LOAD".to_owned(),
        _ => "UNKNOWN".to_owned(),
    }
}
