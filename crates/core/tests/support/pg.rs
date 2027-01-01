use sqlx::postgres::PgPoolOptions;

pub async fn isolated_schema(url: &str, schema_name: &str) -> sqlx::PgPool {
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await
        .expect("connect postgres");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema_name} CASCADE; CREATE SCHEMA {schema_name};"
    )))
    .execute(&admin)
    .await
    .expect("recreate schema");
    admin.close().await;

    let s = schema_name.to_string();
    PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |conn, _meta| {
            let schema = s.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {schema}; SET application_name TO '{schema}';"
                )))
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .expect("connect isolated pool")
}

pub async fn apply_all_migrations(pool: &sqlx::PgPool) {
    // The released round-8 migration checks names database-wide. Multiple
    // scratch schemas share one database, so scope just these four catalog
    // checks to the current schema. Never change the shipped SQLx checksums.
    let mut migrations = sqlx::migrate!("../../migrations");
    let round8 = migrations
        .migrations
        .to_mut()
        .iter_mut()
        .find(|m| m.version == 20261229000003)
        .expect("round-8 migration");
    let sql = round8.sql.as_str().replace(
        "FROM pg_constraint WHERE conname",
        "FROM pg_constraint WHERE connamespace = current_schema()::regnamespace AND conname",
    );
    assert_eq!(sql.matches("connamespace = current_schema()").count(), 4);
    *round8 = sqlx::migrate::Migration::new(
        round8.version,
        round8.description.clone(),
        round8.migration_type,
        sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(sql)),
        round8.no_tx,
    );
    migrations.run(pool).await.expect("apply migrations");
}

pub async fn test_pool(schema_name: &str) -> Option<sqlx::PgPool> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let pool = isolated_schema(&url, schema_name).await;
    apply_all_migrations(&pool).await;
    Some(pool)
}
