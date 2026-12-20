#include <sqlite3.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void die(const char *msg, const char *detail) {
    fprintf(stderr, "E2E FAIL: %s: %s\n", msg, detail ? detail : "(none)");
    exit(1);
}

static void exec_check(sqlite3 *db, const char *sql, const char *expect_substr) {
    sqlite3_stmt *stmt = NULL;
    if (sqlite3_prepare_v2(db, sql, -1, &stmt, NULL) != SQLITE_OK) {
        die("prepare failed", sqlite3_errmsg(db));
    }
    int rc = sqlite3_step(stmt);
    if (rc != SQLITE_ROW) {
        sqlite3_finalize(stmt);
        die("expected row", sql);
    }
    const unsigned char *text = sqlite3_column_text(stmt, 0);
    if (!text) {
        sqlite3_finalize(stmt);
        die("NULL result", sql);
    }
    printf("OK [%s] -> %s\n", sql, (const char *)text);
    if (expect_substr && strstr((const char *)text, expect_substr) == NULL) {
        fprintf(stderr, "Expected substring '%s' in '%s'\n", expect_substr, (const char *)text);
        sqlite3_finalize(stmt);
        exit(1);
    }
    sqlite3_finalize(stmt);
}

int main(void) {
    sqlite3 *db = NULL;
    int flags = SQLITE_OPEN_READONLY | SQLITE_OPEN_URI;
    if (sqlite3_open_v2("file:/data/app.sqlite?mode=ro&immutable=1", &db, flags, NULL) != SQLITE_OK) {
        die("open immutable app.sqlite", db ? sqlite3_errmsg(db) : "oom");
    }

    if (sqlite3_enable_load_extension(db, 1) != SQLITE_OK) {
        die("enable_load_extension", sqlite3_errmsg(db));
    }

    char *err = NULL;
    if (sqlite3_load_extension(db, "/usr/local/lib/libsilt.so", "sqlite3_silt_init", &err) != SQLITE_OK) {
        die("load_extension libsilt.so", err);
    }

    exec_check(db, "SELECT silt_open('catalog', '/data/catalog.silt')", "\"status\":\"ok\"");
    exec_check(db, "SELECT silt_info('catalog')", "\"doc_count\":3");
    exec_check(
        db,
        "SELECT silt_search('catalog', '{\"q\":\"まぐかっぷ\",\"limit\":5}')",
        "\"total_hits\":2"
    );
    exec_check(
        db,
        "SELECT i.id || ':' || i.title || ':' || i.stock || ':' || h.rank "
        "FROM silt_hits('catalog', '{\"q\":\"まぐかっぷ\",\"limit\":20}') AS h "
        "JOIN items AS i ON i.id = h.doc_id "
        "WHERE i.stock > 0 AND i.is_deleted = 0 "
        "ORDER BY h.rank ASC LIMIT 1",
        "102:耐熱 ガラス まぐかっぷ 350ml:15:"
    );
    exec_check(db, "SELECT CAST(silt_close('catalog') AS TEXT)", "1");

    sqlite3_close(db);
    printf("DISTROLESS LOCKED-DOWN E2E PASSED\n");
    return 0;
}
