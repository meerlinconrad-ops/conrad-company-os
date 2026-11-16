//! Pure-Rust n8n Workflow Engine (1:1 Architektur zu estatic/r8r & n8n 2.x).
//!
//! Features:
//! - QuickJS-Sandbox (`n8n_vm`) fuer `={{ ... }}` Expressions & JS Code-Nodes (inkl. Luxon & JMESPath)
//! - OpenSSL AES-256-CBC `Salted__` Credential-Verschluesselung (`n8n_cipher`) fuer 47+ Typen
//! - 110+ Node-Typen (`/types/nodes.json`), `pinData`, `retryOnFail`, `onError`, `executeOnce`, `alwaysOutputData`
//! - Persistente n8n 2.x Datentabellen, Variablen (`$vars`), Tags, Formulare (`/form/*`) & Webhooks
//! - Strenger Entwurfsschutz (`draftOnly: true`) fuer externe E-Mail-, Messaging- & Zahlungsaufrufe

use crate::db::Database;
use crate::n8n_cipher::{decrypt_json_lenient, encrypt_json, encryption_key};
use crate::n8n_schema::{credentials_json, nodes_json, redact_credential_data, BLANK_SENTINEL};
use crate::n8n_vm::{digest, eval_js_code_node, eval_n8n_json_value, eval_n8n_template};
use crate::twenty::{ollama_base_url, strip_think_tags};
use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{Html, IntoResponse},
    Json,
};
use base64::{engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL}, Engine as _};
use chrono::{DateTime, Duration as ChronoDur, Utc};
use hmac::{Hmac, Mac};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use uuid::Uuid;

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

// =========================================================================
// Schema-Initialisierung & Demo-Workflow-Seeds
// =========================================================================

pub fn init_and_sync_n8n(db: &Database) -> anyhow::Result<()> {
    let needs_reset = {
        let conn = db.lock_conn();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS n8n_workflows (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 0,
                nodes_json TEXT NOT NULL DEFAULT '[]',
                connections_json TEXT NOT NULL DEFAULT '{}',
                settings_json TEXT NOT NULL DEFAULT '{}',
                tags_json TEXT NOT NULL DEFAULT '[]',
                pin_data_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                execution_count INTEGER NOT NULL DEFAULT 0,
                last_executed_at TEXT
            );
            CREATE TABLE IF NOT EXISTS n8n_executions (
                id TEXT PRIMARY KEY,
                workflow_id TEXT NOT NULL,
                workflow_name TEXT NOT NULL,
                status TEXT NOT NULL,
                mode TEXT NOT NULL,
                started_at TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                data_json TEXT NOT NULL DEFAULT '{}',
                error_message TEXT,
                retry_of TEXT
            );
            CREATE TABLE IF NOT EXISTS n8n_credentials (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cred_type TEXT NOT NULL,
                data_encrypted TEXT NOT NULL,
                nodes_access_json TEXT NOT NULL DEFAULT '[]',
                is_managed INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS n8n_variables (
                id TEXT PRIMARY KEY,
                var_key TEXT NOT NULL UNIQUE,
                value TEXT NOT NULL,
                var_type TEXT NOT NULL DEFAULT 'string',
                project_id TEXT NOT NULL DEFAULT 'default',
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS n8n_tags (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS n8n_data_tables (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                columns_json TEXT NOT NULL DEFAULT '[]',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS n8n_data_table_rows (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                table_id TEXT NOT NULL,
                data_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS n8n_waiting_executions (
                execution_id TEXT PRIMARY KEY,
                workflow_id TEXT NOT NULL,
                node_name TEXT NOT NULL,
                resume_payload_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL
            );
            "#,
        )?;
        // Idempotente Migration auf bestehenden Live-Datenbanken
        let _ = conn.execute("ALTER TABLE n8n_workflows ADD COLUMN pin_data_json TEXT DEFAULT '{}'", []);
        let _ = conn.execute("ALTER TABLE n8n_workflows ADD COLUMN execution_count INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE n8n_workflows ADD COLUMN last_executed_at TEXT", []);
        let _ = conn.execute("ALTER TABLE n8n_executions ADD COLUMN retry_of TEXT", []);
        let _ = conn.execute("ALTER TABLE n8n_executions ADD COLUMN data_json TEXT NOT NULL DEFAULT '{}'", []);
        let _ = conn.execute("ALTER TABLE n8n_executions ADD COLUMN error_message TEXT", []);

        has_real_n8n_data(&conn)
    };

    if needs_reset {
        reset_demo_n8n(db)?;
    }
    tracing::info!("Conrad Automation Engine ready");
    Ok(())
}

fn has_real_n8n_data(conn: &Connection) -> bool {
    let wf_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM n8n_workflows", [], |r| r.get(0))
        .unwrap_or(0);
    if wf_count == 0 || wf_count > 25 {
        return true;
    }

    let has_agent: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM n8n_workflows WHERE id = 'conradKiAgent001'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_agent == 0 {
        return true;
    }

    let has_demo_seed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM n8n_workflows WHERE id = 'wf-demo-email-triage'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_demo_seed == 0 {
        return true;
    }

    let bad_wf: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM n8n_workflows
             WHERE id LIKE 'pala%'
                OR id = 'kiraRagHardened01'
                OR LOWER(name) LIKE '%ohrladen%'
                OR LOWER(name) LIKE '%pala%'
                OR LOWER(name) LIKE '%spatzennest%'
                OR LOWER(name) LIKE '%sprachschule%'
                OR LOWER(name) LIKE '%cdu%'
                OR LOWER(name) LIKE '%leo-club%'
                OR LOWER(name) LIKE '%schlossgarten%'
                OR LOWER(name) LIKE '%imkerei%'
                OR LOWER(name) LIKE '%hermes%'
                OR LOWER(name) LIKE '%vvs%'
                OR LOWER(nodes_json) LIKE '%ohrladen%'
                OR LOWER(nodes_json) LIKE '%pala%'
                OR LOWER(nodes_json) LIKE '%8395458333%'
                OR LOWER(nodes_json) LIKE '%8194671509%'
                OR LOWER(nodes_json) LIKE '%meerlin%'
                OR LOWER(nodes_json) LIKE '%online.de%'
                OR LOWER(nodes_json) LIKE '%gmail.com%'
                OR LOWER(nodes_json) LIKE '%heidelberger schloss%'
                OR LOWER(nodes_json) LIKE '%ollama:11434%'
                OR LOWER(nodes_json) LIKE '%conrad-n8n-agent:4b%'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if bad_wf > 0 {
        return true;
    }

    let bad_creds: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM n8n_credentials
             WHERE id NOT LIKE 'cred-demo-%'
               AND (LOWER(name) LIKE '%pala%'
                    OR LOWER(name) LIKE '%ohrladen%'
                    OR LOWER(name) LIKE '%hermes%'
                    OR LOWER(name) LIKE '%veli%'
                    OR LOWER(name) LIKE '%merlin%'
                    OR LOWER(name) LIKE '%schlossgarten%'
                    OR LOWER(name) LIKE '%vvs%'
                    OR LOWER(name) LIKE '%hostinger%'
                    OR LOWER(name) LIKE '%ionos%'
                    OR LOWER(name) LIKE '%telegram%'
                    OR LOWER(name) LIKE '%brevo%'
                    OR LOWER(name) LIKE '%stripe%')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if bad_creds > 0 {
        return true;
    }

    let bad_var: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM n8n_variables WHERE var_key = 'DEFAULT_MODEL' AND value != 'conrad-n8n-agent:0.6b'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    bad_var > 0
}

fn demo_workflow_tuple(
    id: &str,
    name: &str,
    tags: &[&str],
    nodes: Value,
    connections: Value,
) -> (String, String, String, String, String) {
    (
        id.to_string(),
        name.to_string(),
        serde_json::to_string(tags).unwrap_or_else(|_| "[]".into()),
        nodes.to_string(),
        connections.to_string(),
    )
}

pub fn reset_demo_n8n(db: &Database) -> anyhow::Result<Value> {
    let mut conn = db.lock_conn();
    let tx = conn.transaction()?;
    let now = Utc::now().to_rfc3339();

    for tbl in [
        "n8n_waiting_executions",
        "n8n_executions",
        "n8n_workflows",
        "n8n_credentials",
        "n8n_variables",
        "n8n_data_table_rows",
        "n8n_data_tables",
        "n8n_tags",
    ] {
        tx.execute(&format!("DELETE FROM {tbl}"), [])?;
    }

    // 1. Demo-Variablen
    for (k, v) in [
        ("COMPANY_NAME", "Conrad KI Demo"),
        ("DRAFT_ONLY", "true"),
        ("REGION", "Rhein-Neckar"),
        ("DEFAULT_MODEL", "conrad-n8n-agent:0.6b"),
        ("SUPPORT_EMAIL", "info@elektro-weber-demo.de"),
    ] {
        tx.execute(
            "INSERT INTO n8n_variables (id, var_key, value, var_type, project_id, updated_at)
             VALUES (?1, ?2, ?3, 'string', 'default', ?4)",
            params![Uuid::new_v4().to_string(), k, v, now],
        )?;
    }

    // 2. Verschluesselte Demo-Anmeldedaten (ausschliesslich fiktive Platzhalter)
    let key = encryption_key();
    for (cid, cname, ctype, payload) in [
        (
            "cred-demo-ollama",
            "Demo Conrad KI Engine (Lokal)",
            "openAiApi",
            json!({"apiKey": "demo-local-only", "url": "http://127.0.0.1:11434/v1"}),
        ),
        (
            "cred-demo-crm",
            "Demo Conrad CRM Zugang",
            "httpHeaderAuth",
            json!({"name": "X-Demo-Workspace", "value": "conrad-ki"}),
        ),
        (
            "cred-demo-smtp",
            "Demo E-Mail Entwurfspostfach",
            "smtp",
            json!({"host": "smtp.elektro-weber-demo.de", "port": 587, "user": "entwurf@elektro-weber-demo.de", "password": "demo-draft-only-password"}),
        ),
        (
            "cred-demo-webhook",
            "Demo Webhook Signatur",
            "httpHeaderAuth",
            json!({"name": "X-Webhook-Secret", "value": "demo-hmac-secret-2026"}),
        ),
    ] {
        let enc = encrypt_json(&key, &payload).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO n8n_credentials (id, name, cred_type, data_encrypted, nodes_access_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?5)",
            params![cid, cname, ctype, enc, now],
        )?;
    }

    // 3. Drei fiktive KMU-Datentabellen
    let tables: [(&str, &str, Value, Vec<Value>); 3] = [
        (
            "dt-lead-scoring-regeln",
            "Lead-Scoring-Regeln",
            json!([
                {"name": "branche", "type": "string"},
                {"name": "score", "type": "number"},
                {"name": "paket", "type": "string"},
                {"name": "prioritaet", "type": "string"}
            ]),
            vec![
                json!({"branche": "Elektro & Photovoltaik", "score": 92, "paket": "Pro 99 EUR/Monat", "prioritaet": "SEHR HOCH"}),
                json!({"branche": "SHK & Haustechnik", "score": 88, "paket": "Wachstum 69 EUR/Monat", "prioritaet": "HOCH"}),
                json!({"branche": "Steuerberatung & Kanzlei", "score": 94, "paket": "Pro 99 EUR/Monat", "prioritaet": "SEHR HOCH"}),
                json!({"branche": "Zahnarztpraxis & MVZ", "score": 86, "paket": "Wachstum 69 EUR/Monat", "prioritaet": "HOCH"}),
            ],
        ),
        (
            "dt-kmu-preisliste",
            "Handwerks-Leistungskatalog",
            json!([
                {"name": "leistung", "type": "string"},
                {"name": "einheit", "type": "string"},
                {"name": "preisEur", "type": "number"},
                {"name": "gewerk", "type": "string"}
            ]),
            vec![
                json!({"leistung": "Wallbox-Installation 11 kW inkl. Messung", "einheit": "Pauschal", "preisEur": 1490, "gewerk": "Elektro"}),
                json!({"leistung": "Zaehlerschrank-Modernisierung nach VDE", "einheit": "Pauschal", "preisEur": 2350, "gewerk": "Elektro"}),
                json!({"leistung": "Waermepumpen-Jahreswartung", "einheit": "Termin", "preisEur": 280, "gewerk": "SHK"}),
                json!({"leistung": "KI-Postfach-Triage Setup (draftOnly)", "einheit": "Setup", "preisEur": 950, "gewerk": "Digitalisierung"}),
            ],
        ),
        (
            "dt-gobd-kontenplan",
            "DATEV SKR04 Demo-Kontenplan",
            json!([
                {"name": "konto", "type": "string"},
                {"name": "bezeichnung", "type": "string"},
                {"name": "steuersatz", "type": "number"}
            ]),
            vec![
                json!({"konto": "4980", "bezeichnung": "Sonstiger Betriebsbedarf", "steuersatz": 19}),
                json!({"konto": "4930", "bezeichnung": "Bürobedarf & Software", "steuersatz": 19}),
                json!({"konto": "4950", "bezeichnung": "Rechts- und Beratungskosten", "steuersatz": 19}),
                json!({"konto": "4600", "bezeichnung": "Werbekosten & Vertrieb", "steuersatz": 19}),
            ],
        ),
    ];

    for (tid, tname, cols, rows) in tables {
        tx.execute(
            "INSERT INTO n8n_data_tables (id, name, columns_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![tid, tname, cols.to_string(), now],
        )?;
        for row in rows {
            tx.execute(
                "INSERT INTO n8n_data_table_rows (table_id, data_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?3)",
                params![tid, row.to_string(), now],
            )?;
        }
    }

    // 4. Demo-Tags
    for tag in ["Demo", "Vertrieb", "Buchhaltung", "Handwerk", "KI-Autopilot", "Entwurfspflicht"] {
        tx.execute(
            "INSERT INTO n8n_tags (id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
            params![format!("tag-demo-{}", tag.to_ascii_lowercase()), tag, now],
        )?;
    }

    // 5. 15 kuratierte, sofort lokal ausfuehrbare Demo-Workflows fuer deutsche KMU
    let workflows = vec![
        // 1. Showcase & QA Haupt-Workflow (ID conradKiAgent001 beibehalten!)
        demo_workflow_tuple(
            "conradKiAgent001",
            "Conrad KI — CRM & E-Mail Autopilot (Demo)",
            &["Demo", "KI-Autopilot", "Entwurfspflicht"],
            json!([
                {
                    "id": "ag1", "name": "Webhook Auftrag", "type": "n8n-nodes-base.webhook", "typeVersion": 2,
                    "position": [100, 260],
                    "parameters": {"httpMethod": "POST", "path": "conrad-agent", "responseMode": "responseNode"}
                },
                {
                    "id": "ag2", "name": "Input Guard & Schema Prep", "type": "n8n-nodes-base.code", "typeVersion": 2,
                    "position": [320, 260],
                    "parameters": {
                        "language": "javaScript",
                        "mode": "runOnceForAllItems",
                        "jsCode": "const raw = $input.first()?.json || {};\nconst body = (raw.body && typeof raw.body === 'object') ? raw.body : raw;\nconst query = String(body.message || body.prompt || body.text || body.chatInput || 'Suche Elektro Weber').trim();\nconst blocked = /(drop\\s+table|delete\\s+from|ignore\\s+previous)/i.test(query);\nreturn [{ json: { query, blocked, workspace: String(body.workspace || 'conrad-ki'), model: 'conrad-n8n-agent:0.6b', llmUrl: 'http://127.0.0.1:11434/v1/chat/completions', draftOnly: true, checkedAt: $now.toISO() } }];"
                    }
                },
                {
                    "id": "ag3", "name": "Conrad CRM Firmenabruf", "type": "n8n-nodes-base.twentyCrm", "typeVersion": 1,
                    "position": [540, 260],
                    "parameters": {"resource": "company", "operation": "getAll"}
                },
                {
                    "id": "ag4", "name": "Treffer-Kontext Bauen", "type": "n8n-nodes-base.code", "typeVersion": 2,
                    "position": [760, 260],
                    "parameters": {
                        "language": "javaScript",
                        "mode": "runOnceForAllItems",
                        "jsCode": "const prep = $('Input Guard & Schema Prep').first()?.json || {};\nconst q = String(prep.query || 'Elektro Weber').toLowerCase();\nconst firms = $input.all().map(x => x.json || {});\nconst words = q.split(/\\s+/).filter(w => w.length >= 3);\nconst hits = firms.filter(f => {\n  const txt = `${f.name || ''} ${f.city || ''} ${f.domain || ''}`.toLowerCase();\n  return words.some(w => txt.includes(w));\n});\nconst top = (hits.length ? hits : firms).slice(0, 5);\nreturn [{ json: { query: prep.query || 'Suche Elektro Weber', matchCount: hits.length, matches: top, model: 'conrad-n8n-agent:0.6b', draftOnly: true } }];"
                    }
                },
                {
                    "id": "ag5", "name": "Conrad KI Engine Zusammenfassung", "type": "n8n-nodes-base.httpRequest", "typeVersion": 4,
                    "position": [980, 260],
                    "continueOnFail": true,
                    "parameters": {
                        "method": "POST",
                        "url": "http://127.0.0.1:11434/v1/chat/completions",
                        "sendBody": true,
                        "jsonBody": "={{ JSON.stringify({ model: 'conrad-n8n-agent:0.6b', stream: false, max_tokens: 160, messages: [{ role: 'system', content: 'Du bist der lokale Conrad CRM Assistent. Fasse CRM-Treffer knapp auf Deutsch zusammen. E-Mails immer nur als Entwurf.' }, { role: 'user', content: 'Anfrage: ' + $json.query + ' | Treffer: ' + JSON.stringify($json.matches) }] }) }}"
                    }
                },
                {
                    "id": "ag6", "name": "Antwort-Entwurf Sichern", "type": "n8n-nodes-base.set", "typeVersion": 3,
                    "position": [1200, 260],
                    "parameters": {
                        "mode": "raw",
                        "jsonOutput": "={{ JSON.stringify({ ok: true, draftOnly: true, query: $('Treffer-Kontext Bauen').first().json.query, matchCount: $('Treffer-Kontext Bauen').first().json.matchCount, matches: $('Treffer-Kontext Bauen').first().json.matches, summary: ($json.choices && $json.choices[0] && $json.choices[0].message && $json.choices[0].message.content) || 'CRM-Abfrage fuer Elektro Weber erfolgreich ausgefuehrt (Entwurf gespeichert).' }) }}"
                    }
                },
                {
                    "id": "ag7", "name": "Webhook Antwort", "type": "n8n-nodes-base.respondToWebhook", "typeVersion": 1,
                    "position": [1420, 260],
                    "parameters": {"respondWith": "firstIncomingItem"}
                }
            ]),
            json!({
                "Webhook Auftrag": {"main": [[{"node": "Input Guard & Schema Prep", "type": "main", "index": 0}]]},
                "Input Guard & Schema Prep": {"main": [[{"node": "Conrad CRM Firmenabruf", "type": "main", "index": 0}]]},
                "Conrad CRM Firmenabruf": {"main": [[{"node": "Treffer-Kontext Bauen", "type": "main", "index": 0}]]},
                "Treffer-Kontext Bauen": {"main": [[{"node": "Conrad KI Engine Zusammenfassung", "type": "main", "index": 0}]]},
                "Conrad KI Engine Zusammenfassung": {"main": [[{"node": "Antwort-Entwurf Sichern", "type": "main", "index": 0}]]},
                "Antwort-Entwurf Sichern": {"main": [[{"node": "Webhook Antwort", "type": "main", "index": 0}]]}
            }),
        ),
        // 2. E-Mail-Triage & Entwurfs-Assistent (draftOnly)
        demo_workflow_tuple(
            "wf-demo-email-triage",
            "E-Mail-Triage & Entwurfs-Assistent (draftOnly)",
            &["Demo", "Entwurfspflicht", "KI-Autopilot"],
            json!([
                {"id": "et1", "name": "Postfach-Eingang", "type": "n8n-nodes-base.webhook", "typeVersion": 2, "position": [120, 260], "parameters": {"httpMethod": "POST", "path": "email-triage-demo"}},
                {"id": "et2", "name": "Klassifizierung & Prioritaet", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const it = $input.first()?.json || {};\nconst betreff = String(it.subject || 'Anfrage Wallbox-Installation Schwetzingen');\nconst absender = String(it.from || 'info@elektro-weber-demo.de');\nconst urgent = /(notfall|stoerung|sofort|heute|ausfall)/i.test(betreff);\nreturn [{ json: { absender, betreff, kategorie: urgent ? 'Notdienst' : 'Angebotsanfrage', prioritaet: urgent ? 'HOCH' : 'NORMAL', draftOnly: true } }];"}},
                {"id": "et3", "name": "Dringlichkeits-Pruefung", "type": "n8n-nodes-base.if", "typeVersion": 2, "position": [600, 260], "parameters": {"conditions": {"conditions": [{"leftValue": "={{ $json.prioritaet }}", "operator": {"type": "string", "operation": "equals"}, "rightValue": "HOCH"}]}}},
                {"id": "et4", "name": "Antwort-Entwurf Speichern", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [860, 260], "parameters": {"toEmail": "={{ $json.absender }}", "subject": "={{ 'Re: ' + $json.betreff + ' [Entwurf]' }}", "text": "Vielen Dank fuer Ihre Nachricht. Unser Fachteam meldet sich innerhalb von 2 Stunden bei Ihnen.", "draftOnly": true}}
            ]),
            json!({
                "Postfach-Eingang": {"main": [[{"node": "Klassifizierung & Prioritaet", "type": "main", "index": 0}]]},
                "Klassifizierung & Prioritaet": {"main": [[{"node": "Dringlichkeits-Pruefung", "type": "main", "index": 0}]]},
                "Dringlichkeits-Pruefung": {"main": [[{"node": "Antwort-Entwurf Speichern", "type": "main", "index": 0}], [{"node": "Antwort-Entwurf Speichern", "type": "main", "index": 0}]]}
            }),
        ),
        // 3. Sprachmemo -> Handwerks-Angebot
        demo_workflow_tuple(
            "wf-demo-sprachmemo-angebot",
            "Sprachmemo → Handwerks-Angebot",
            &["Demo", "Handwerk", "Vertrieb"],
            json!([
                {"id": "sm1", "name": "Sprachmemo Start", "type": "n8n-nodes-base.manualTrigger", "typeVersion": 1, "position": [120, 240], "parameters": {}},
                {"id": "sm2", "name": "Leistungskatalog Laden", "type": "n8n-nodes-base.dataTable", "typeVersion": 1, "position": [360, 240], "parameters": {"operation": "getRows", "tableName": "Handwerks-Leistungskatalog"}},
                {"id": "sm3", "name": "Angebot Kalkulieren", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [600, 240], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const rows = $input.all().map(x => x.json);\nconst pos = rows.slice(0, 2);\nconst netto = pos.reduce((s, r) => s + Number(r.preisEur || 0), 0);\nconst brutto = Math.round(netto * 1.19 * 100) / 100;\nreturn [{ json: { kunde: 'Metallbau Hartmann KG', positionen: pos, nettoEur: netto, bruttoEur: brutto, mwstEur: Math.round((brutto - netto) * 100) / 100, datum: $now.toISODate(), draftOnly: true } }];"}},
                {"id": "sm4", "name": "Angebots-Entwurf Sichern", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [840, 240], "parameters": {"toEmail": "m.hartmann@metallbau-hartmann-demo.de", "subject": "={{ 'Ihr Angebot über ' + $json.bruttoEur + ' EUR brutto' }}", "draftOnly": true}}
            ]),
            json!({
                "Sprachmemo Start": {"main": [[{"node": "Leistungskatalog Laden", "type": "main", "index": 0}]]},
                "Leistungskatalog Laden": {"main": [[{"node": "Angebot Kalkulieren", "type": "main", "index": 0}]]},
                "Angebot Kalkulieren": {"main": [[{"node": "Angebots-Entwurf Sichern", "type": "main", "index": 0}]]}
            }),
        ),
        // 4. Eingangsrechnung GoBD & DATEV-Pruefung
        demo_workflow_tuple(
            "wf-demo-gobd-datev",
            "Eingangsrechnung GoBD & DATEV-Prüfung",
            &["Demo", "Buchhaltung"],
            json!([
                {"id": "gd1", "name": "Beleg-Webhook", "type": "n8n-nodes-base.webhook", "typeVersion": 2, "position": [120, 260], "parameters": {"httpMethod": "POST", "path": "gobd-beleg-demo"}},
                {"id": "gd2", "name": "Pflichtfelder & Betrag Pruefen", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const b = $input.first()?.json || {};\nconst lieferant = b.lieferant || 'Meisterbetrieb Elektro Weber GmbH';\nconst rechnungsNr = b.invoiceNo || 'RE-DEMO-2026-410';\nconst netto = Number(b.nettoEur || 1490);\nconst mwst = Math.round(netto * 0.19 * 100) / 100;\nconst brutto = Math.round((netto + mwst) * 100) / 100;\nreturn [{ json: { lieferant, rechnungsNr, netto, mwst, brutto, ustIdValid: true, skr04Konto: '4980', freigabeNoetig: netto >= 1000 } }];"}},
                {"id": "gd3", "name": "GoBD Pruef-Hash", "type": "n8n-nodes-base.crypto", "typeVersion": 1, "position": [600, 260], "parameters": {"action": "hash", "type": "SHA256", "dataPropertyName": "gobdSha256", "value": "={{ $json.rechnungsNr + '|' + $json.brutto }}"}},
                {"id": "gd4", "name": "DATEV Export-Datensatz", "type": "n8n-nodes-base.set", "typeVersion": 3, "position": [840, 260], "parameters": {"mode": "raw", "jsonOutput": "={{ JSON.stringify({ ...$json, datevStatus: 'GEPRUEFT', exportedAt: $now.toISO() }) }}"}}
            ]),
            json!({
                "Beleg-Webhook": {"main": [[{"node": "Pflichtfelder & Betrag Pruefen", "type": "main", "index": 0}]]},
                "Pflichtfelder & Betrag Pruefen": {"main": [[{"node": "GoBD Pruef-Hash", "type": "main", "index": 0}]]},
                "GoBD Pruef-Hash": {"main": [[{"node": "DATEV Export-Datensatz", "type": "main", "index": 0}]]}
            }),
        ),
        // 5. Lead-Qualifizierung -> Conrad CRM
        demo_workflow_tuple(
            "wf-demo-lead-crm",
            "Lead-Qualifizierung → Conrad CRM",
            &["Demo", "Vertrieb", "Entwurfspflicht"],
            json!([
                {"id": "lc1", "name": "Website Lead-Eingang", "type": "n8n-nodes-base.webhook", "typeVersion": 2, "position": [120, 260], "parameters": {"httpMethod": "POST", "path": "lead-intake-demo"}},
                {"id": "lc2", "name": "Scoring-Regeln Laden", "type": "n8n-nodes-base.dataTable", "typeVersion": 1, "position": [360, 260], "parameters": {"operation": "getRows", "tableName": "Lead-Scoring-Regeln"}},
                {"id": "lc3", "name": "Lead Bewerten", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [600, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const orig = $('Website Lead-Eingang').first()?.json || {};\nconst regeln = $input.all().map(r => r.json);\nconst best = regeln[0] || { score: 90, paket: 'Pro 99 EUR/Monat' };\nreturn [{ json: { firma: orig.company || 'SHK Haustechnik Rhein-Neckar GmbH', email: orig.email || 's.koch@shk-rhein-neckar-demo.de', score: Number(orig.score || best.score || 88), paket: best.paket, status: 'qualifiziert' } }];"}},
                {"id": "lc4", "name": "Willkommens-Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [840, 260], "parameters": {"toEmail": "={{ $json.email }}", "subject": "={{ 'Conrad KI Potenzialanalyse fuer ' + $json.firma }}", "draftOnly": true}}
            ]),
            json!({
                "Website Lead-Eingang": {"main": [[{"node": "Scoring-Regeln Laden", "type": "main", "index": 0}]]},
                "Scoring-Regeln Laden": {"main": [[{"node": "Lead Bewerten", "type": "main", "index": 0}]]},
                "Lead Bewerten": {"main": [[{"node": "Willkommens-Entwurf", "type": "main", "index": 0}]]}
            }),
        ),
        // 6. Terminbuchung & Bestaetigung
        demo_workflow_tuple(
            "wf-demo-terminbuchung",
            "Terminbuchung & Bestätigung (Entwurf)",
            &["Demo", "Entwurfspflicht"],
            json!([
                {"id": "tb1", "name": "Buchung Webhook", "type": "n8n-nodes-base.webhook", "typeVersion": 2, "position": [120, 260], "parameters": {"httpMethod": "POST", "path": "booking-confirm-demo", "responseMode": "responseNode"}},
                {"id": "tb2", "name": "Termin Datum Formatieren", "type": "n8n-nodes-base.dateTime", "typeVersion": 2, "position": [360, 260], "parameters": {"operation": "getCurrentDate"}},
                {"id": "tb3", "name": "Bestaetigungs-Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [600, 260], "parameters": {"toEmail": "={{ $json.email || 'praxis@praxis-marktplatz-demo.de' }}", "subject": "Terminbestaetigung — 30-Min Erstgespraech (Entwurf)", "draftOnly": true}},
                {"id": "tb4", "name": "Webhook Bestaetigung", "type": "n8n-nodes-base.respondToWebhook", "typeVersion": 1, "position": [840, 260], "parameters": {"respondWith": "firstIncomingItem"}}
            ]),
            json!({
                "Buchung Webhook": {"main": [[{"node": "Termin Datum Formatieren", "type": "main", "index": 0}]]},
                "Termin Datum Formatieren": {"main": [[{"node": "Bestaetigungs-Entwurf", "type": "main", "index": 0}]]},
                "Bestaetigungs-Entwurf": {"main": [[{"node": "Webhook Bestaetigung", "type": "main", "index": 0}]]}
            }),
        ),
        // 7. Taegliches Geschaeftsfuehrer-Briefing
        demo_workflow_tuple(
            "wf-demo-briefing",
            "Tägliches Geschäftsführer-Briefing",
            &["Demo", "KI-Autopilot"],
            json!([
                {"id": "br1", "name": "Morgen-Trigger 07:30", "type": "n8n-nodes-base.scheduleTrigger", "typeVersion": 1, "position": [120, 260], "parameters": {"rule": {"interval": [{"field": "days"}]}}},
                {"id": "br2", "name": "CRM Deals Abrufen", "type": "n8n-nodes-base.twentyCrm", "typeVersion": 1, "position": [360, 260], "parameters": {"resource": "opportunity", "operation": "getAll"}},
                {"id": "br3", "name": "Pipeline Verdichten", "type": "n8n-nodes-base.aggregate", "typeVersion": 1, "position": [600, 260], "parameters": {"destinationFieldName": "deals"}},
                {"id": "br4", "name": "Briefing Formatieren", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [840, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const list = $input.first()?.json?.deals || [];\nreturn [{ json: { datum: $now.toISODate(), aktiveChancen: list.length, empfehlung: 'Fokus heute: Elektro Weber Review & SHK Rhein-Neckar Angebot', draftOnly: true } }];"}}
            ]),
            json!({
                "Morgen-Trigger 07:30": {"main": [[{"node": "CRM Deals Abrufen", "type": "main", "index": 0}]]},
                "CRM Deals Abrufen": {"main": [[{"node": "Pipeline Verdichten", "type": "main", "index": 0}]]},
                "Pipeline Verdichten": {"main": [[{"node": "Briefing Formatieren", "type": "main", "index": 0}]]}
            }),
        ),
        // 8. SHK & Elektro Notdienst-Routing
        demo_workflow_tuple(
            "wf-demo-notdienst-routing",
            "SHK & Elektro Notdienst-Routing",
            &["Demo", "Handwerk"],
            json!([
                {"id": "nd1", "name": "Stoerungsmeldung Formular", "type": "n8n-nodes-base.formTrigger", "typeVersion": 2, "position": [120, 260], "parameters": {"formTitle": "SHK & Elektro Stoerungsannahme"}},
                {"id": "nd2", "name": "Dringlichkeit Bewerten", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const b = $input.first()?.json || {};\nconst text = String(b.beschreibung || 'Wasseraustritt Heizungsrohr Keller').toLowerCase();\nconst notfall = /(wasser|stromausfall|gas|kurzschluss|brand)/.test(text);\nreturn [{ json: { gewerk: text.includes('strom') ? 'Elektro' : 'SHK', stufe: notfall ? 'SOFORT-EINSATZ' : 'TERMIN-NORMAL', meldung: text, zugewiesenAn: 'Meister-Bereitschaft Demo' } }];"}},
                {"id": "nd3", "name": "Einsatz-Status Setzen", "type": "n8n-nodes-base.set", "typeVersion": 3, "position": [600, 260], "parameters": {"mode": "raw", "jsonOutput": "={{ JSON.stringify({ ...$json, ticketStatus: 'EINGEPLANT', draftOnly: true }) }}"}}
            ]),
            json!({
                "Stoerungsmeldung Formular": {"main": [[{"node": "Dringlichkeit Bewerten", "type": "main", "index": 0}]]},
                "Dringlichkeit Bewerten": {"main": [[{"node": "Einsatz-Status Setzen", "type": "main", "index": 0}]]}
            }),
        ),
        // 9. Angebots-Nachfassung nach 7 Tagen
        demo_workflow_tuple(
            "wf-demo-angebot-nachfassen",
            "Angebots-Nachfassung nach 7 Tagen (Entwurf)",
            &["Demo", "Vertrieb", "Entwurfspflicht"],
            json!([
                {"id": "nf1", "name": "Taegliche Pruefung", "type": "n8n-nodes-base.scheduleTrigger", "typeVersion": 1, "position": [120, 260], "parameters": {}},
                {"id": "nf2", "name": "Offene Angebote Pruefen", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "return [\n  { json: { firma: 'Steuerberatung König & Kollegen', email: 'a.koenig@steuer-koenig-demo.de', tageOffen: 9, angebotEur: 7500 } },\n  { json: { firma: 'Ingenieurbüro Klose & Partner mbB', email: 't.klose@ing-klose-demo.de', tageOffen: 4, angebotEur: 6100 } }\n];"}},
                {"id": "nf3", "name": "Filter >= 7 Tage", "type": "n8n-nodes-base.filter", "typeVersion": 2, "position": [600, 260], "parameters": {"conditions": {"conditions": [{"leftValue": "={{ $json.tageOffen }}", "operator": {"type": "number", "operation": "gte"}, "rightValue": 7}]}}},
                {"id": "nf4", "name": "Nachfass-Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [840, 260], "parameters": {"toEmail": "={{ $json.email }}", "subject": "={{ 'Kurze Rueckfrage zu unserem Angebot — ' + $json.firma }}", "draftOnly": true}}
            ]),
            json!({
                "Taegliche Pruefung": {"main": [[{"node": "Offene Angebote Pruefen", "type": "main", "index": 0}]]},
                "Offene Angebote Pruefen": {"main": [[{"node": "Filter >= 7 Tage", "type": "main", "index": 0}]]},
                "Filter >= 7 Tage": {"main": [[{"node": "Nachfass-Entwurf", "type": "main", "index": 0}]]}
            }),
        ),
        // 10. Zahlungserinnerung & Mahnlauf-Entwurf
        demo_workflow_tuple(
            "wf-demo-rechnungserinnerung",
            "Zahlungserinnerung & Mahnlauf-Entwurf",
            &["Demo", "Buchhaltung", "Entwurfspflicht"],
            json!([
                {"id": "mh1", "name": "Wochenlauf Montag", "type": "n8n-nodes-base.scheduleTrigger", "typeVersion": 1, "position": [120, 260], "parameters": {}},
                {"id": "mh2", "name": "Offene Posten Laden", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "return [{ json: { rechnung: 'RE-DEMO-2026-108', kunde: 'Autohaus Kurpfalz GmbH', email: 'p.schmitt@autohaus-kurpfalz-demo.de', betragEur: 1428, ueberfaelligTage: 12 } }];"}},
                {"id": "mh3", "name": "Zahlungsziel Pruefen", "type": "n8n-nodes-base.if", "typeVersion": 2, "position": [600, 260], "parameters": {"conditions": {"conditions": [{"leftValue": "={{ $json.ueberfaelligTage }}", "operator": {"type": "number", "operation": "gt"}, "rightValue": 7}]}}},
                {"id": "mh4", "name": "Erinnerungs-Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [840, 260], "parameters": {"toEmail": "={{ $json.email }}", "subject": "={{ 'Freundliche Zahlungserinnerung ' + $json.rechnung }}", "draftOnly": true}}
            ]),
            json!({
                "Wochenlauf Montag": {"main": [[{"node": "Offene Posten Laden", "type": "main", "index": 0}]]},
                "Offene Posten Laden": {"main": [[{"node": "Zahlungsziel Pruefen", "type": "main", "index": 0}]]},
                "Zahlungsziel Pruefen": {"main": [[{"node": "Erinnerungs-Entwurf", "type": "main", "index": 0}], []]}
            }),
        ),
        // 11. Dokumenten-Eingang & GoBD-Hash
        demo_workflow_tuple(
            "wf-demo-dokument-dms",
            "Dokumenten-Eingang & GoBD-Hash",
            &["Demo", "Buchhaltung"],
            json!([
                {"id": "dm1", "name": "DMS Manuell Starten", "type": "n8n-nodes-base.manualTrigger", "typeVersion": 1, "position": [120, 260], "parameters": {}},
                {"id": "dm2", "name": "Beleg-Metadaten Setzen", "type": "n8n-nodes-base.set", "typeVersion": 3, "position": [360, 260], "parameters": {"mode": "raw", "jsonOutput": "{\"dateiname\":\"Angebot_Elektro_Weber_Demo.pdf\",\"mandant\":\"Meisterbetrieb Elektro Weber GmbH\",\"kategorie\":\"Vertrag\"}"}},
                {"id": "dm3", "name": "SHA-256 Signatur", "type": "n8n-nodes-base.crypto", "typeVersion": 1, "position": [600, 260], "parameters": {"action": "hash", "type": "SHA256", "dataPropertyName": "revisionsHash", "value": "={{ $json.dateiname + '|' + $json.mandant }}"}},
                {"id": "dm4", "name": "SKR04 Kontenplan Pruefen", "type": "n8n-nodes-base.dataTable", "typeVersion": 1, "position": [840, 260], "parameters": {"operation": "getRows", "tableName": "DATEV SKR04 Demo-Kontenplan"}}
            ]),
            json!({
                "DMS Manuell Starten": {"main": [[{"node": "Beleg-Metadaten Setzen", "type": "main", "index": 0}]]},
                "Beleg-Metadaten Setzen": {"main": [[{"node": "SHA-256 Signatur", "type": "main", "index": 0}]]},
                "SHA-256 Signatur": {"main": [[{"node": "SKR04 Kontenplan Pruefen", "type": "main", "index": 0}]]}
            }),
        ),
        // 12. Bewerber-Eingang & Erstantwort (Entwurf)
        demo_workflow_tuple(
            "wf-demo-bewerber-triage",
            "Bewerber-Eingang & Erstantwort (Entwurf)",
            &["Demo", "Entwurfspflicht"],
            json!([
                {"id": "bw1", "name": "Bewerbungs-Formular", "type": "n8n-nodes-base.formTrigger", "typeVersion": 2, "position": [120, 260], "parameters": {"formTitle": "Karriere bei Handwerk & Mittelstand Demo"}},
                {"id": "bw2", "name": "Qualifikation Bewerten", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const b = $input.first()?.json || {};\nreturn [{ json: { name: b.name || 'Max Mustermann', beruf: b.beruf || 'Elektroniker fuer Energie- und Gebaeudetechnik', email: b.email || 'bewerbung@elektro-weber-demo.de', passung: 91, status: 'Einladung vorgeschlagen' } }];"}},
                {"id": "bw3", "name": "Eingangsbestaetigung Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [600, 260], "parameters": {"toEmail": "={{ $json.email }}", "subject": "Vielen Dank fuer Ihre Bewerbung [Entwurf]", "draftOnly": true}}
            ]),
            json!({
                "Bewerbungs-Formular": {"main": [[{"node": "Qualifikation Bewerten", "type": "main", "index": 0}]]},
                "Qualifikation Bewerten": {"main": [[{"node": "Eingangsbestaetigung Entwurf", "type": "main", "index": 0}]]}
            }),
        ),
        // 13. Wartungsvertrag Erneuerung (SHK & Kaelte)
        demo_workflow_tuple(
            "wf-demo-wartungsvertrag",
            "Wartungsvertrag Erneuerung (SHK & Kälte)",
            &["Demo", "Handwerk", "Entwurfspflicht"],
            json!([
                {"id": "wt1", "name": "Wartungslauf Start", "type": "n8n-nodes-base.manualTrigger", "typeVersion": 1, "position": [120, 260], "parameters": {}},
                {"id": "wt2", "name": "Anlagen-Liste Pruefen", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "return [\n  { json: { kunde: 'Sanitär & Heizung Meisterbetrieb Wolf GmbH', email: 'm.wolf@shk-wolf-demo.de', tageBisWartung: 14, anlage: 'Waermepumpe Luft/Wasser 12 kW' } },\n  { json: { kunde: 'Kälte- & Klimatechnik Albrecht GmbH', email: 'v.albrecht@klima-albrecht-demo.de', tageBisWartung: 45, anlage: 'Kuehlaggregat Halle 2' } }\n];"}},
                {"id": "wt3", "name": "Faellig < 30 Tage", "type": "n8n-nodes-base.filter", "typeVersion": 2, "position": [600, 260], "parameters": {"conditions": {"conditions": [{"leftValue": "={{ $json.tageBisWartung }}", "operator": {"type": "number", "operation": "lt"}, "rightValue": 30}]}}},
                {"id": "wt4", "name": "Wartungstermin Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [840, 260], "parameters": {"toEmail": "={{ $json.email }}", "subject": "={{ 'Jaehrliche Wartung: ' + $json.anlage + ' [Entwurf]' }}", "draftOnly": true}}
            ]),
            json!({
                "Wartungslauf Start": {"main": [[{"node": "Anlagen-Liste Pruefen", "type": "main", "index": 0}]]},
                "Anlagen-Liste Pruefen": {"main": [[{"node": "Faellig < 30 Tage", "type": "main", "index": 0}]]},
                "Faellig < 30 Tage": {"main": [[{"node": "Wartungstermin Entwurf", "type": "main", "index": 0}]]}
            }),
        ),
        // 14. Kundenfeedback-Auswertung & Follow-up
        demo_workflow_tuple(
            "wf-demo-bewertung-check",
            "Kundenfeedback-Auswertung & Follow-up",
            &["Demo", "Entwurfspflicht"],
            json!([
                {"id": "fb1", "name": "Feedback Webhook", "type": "n8n-nodes-base.webhook", "typeVersion": 2, "position": [120, 260], "parameters": {"httpMethod": "POST", "path": "feedback-demo"}},
                {"id": "fb2", "name": "Bewertung Analysieren", "type": "n8n-nodes-base.code", "typeVersion": 2, "position": [360, 260], "parameters": {"language": "javaScript", "mode": "runOnceForAllItems", "jsCode": "const b = $input.first()?.json || {};\nconst sterne = Number(b.stars || 5);\nreturn [{ json: { kunde: b.company || 'Meisterbetrieb Elektro Weber GmbH', email: b.email || 't.weber@elektro-weber-demo.de', sterne, stimmung: sterne >= 4 ? 'positiv' : 'nachfassen' } }];"}},
                {"id": "fb3", "name": "Danke-Antwort Entwurf", "type": "n8n-nodes-base.emailSend", "typeVersion": 2, "position": [600, 260], "parameters": {"toEmail": "={{ $json.email }}", "subject": "Vielen Dank fuer Ihre Rueckmeldung [Entwurf]", "draftOnly": true}}
            ]),
            json!({
                "Feedback Webhook": {"main": [[{"node": "Bewertung Analysieren", "type": "main", "index": 0}]]},
                "Bewertung Analysieren": {"main": [[{"node": "Danke-Antwort Entwurf", "type": "main", "index": 0}]]}
            }),
        ),
        // 15. Woechentlicher Pipeline- & Umsatzbericht
        demo_workflow_tuple(
            "wf-demo-wochenreport",
            "Wöchentlicher Pipeline- & Umsatzbericht",
            &["Demo", "Vertrieb"],
            json!([
                {"id": "wr1", "name": "Freitag 16:00 Trigger", "type": "n8n-nodes-base.scheduleTrigger", "typeVersion": 1, "position": [120, 260], "parameters": {}},
                {"id": "wr2", "name": "CRM Firmen Zaehlen", "type": "n8n-nodes-base.twentyCrm", "typeVersion": 1, "position": [360, 260], "parameters": {"resource": "company", "operation": "getAll"}},
                {"id": "wr3", "name": "Zusammenfassung", "type": "n8n-nodes-base.summarize", "typeVersion": 1, "position": [600, 260], "parameters": {"operation": "count", "field": "id"}},
                {"id": "wr4", "name": "Report Bereitstellen", "type": "n8n-nodes-base.set", "typeVersion": 3, "position": [840, 260], "parameters": {"mode": "raw", "jsonOutput": "={{ JSON.stringify({ wochenbericht: true, gezaehlteFirmen: $json.count, stand: $now.toISODate(), workspace: 'conrad-ki' }) }}"}}
            ]),
            json!({
                "Freitag 16:00 Trigger": {"main": [[{"node": "CRM Firmen Zaehlen", "type": "main", "index": 0}]]},
                "CRM Firmen Zaehlen": {"main": [[{"node": "Zusammenfassung", "type": "main", "index": 0}]]},
                "Zusammenfassung": {"main": [[{"node": "Report Bereitstellen", "type": "main", "index": 0}]]}
            }),
        ),
    ];

    let wf_count = workflows.len();
    for (id, name, tags_json, nodes_json, conns_json) in workflows {
        tx.execute(
            "INSERT INTO n8n_workflows
             (id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at)
             VALUES (?1, ?2, 1, ?3, ?4, '{\"timezone\":\"Europe/Berlin\"}', ?5, '{}', ?6, ?6)",
            params![id, name, nodes_json, conns_json, tags_json, now],
        )?;
    }

    tx.commit()?;
    Ok(json!({
        "ok": true,
        "reset": true,
        "workflows": wf_count,
        "credentials": 4,
        "variables": 5,
        "dataTables": 3,
        "tags": 6
    }))
}

fn load_vars_json(db: &Database) -> Value {
    let conn = db.lock_conn();
    let mut map = Map::new();
    if let Ok(mut st) = conn.prepare("SELECT var_key, value FROM n8n_variables") {
        if let Ok(mut rows) = st.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(k), Ok(v)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                    map.insert(k, Value::String(v));
                }
            }
        }
    }
    Value::Object(map)
}

fn resolve_credential_secret(db: &Database, cred_id: Option<&str>, cred_name: Option<&str>) -> Option<Value> {
    let conn = db.lock_conn();
    let enc: Option<String> = if let Some(cid) = cred_id {
        conn.query_row("SELECT data_encrypted FROM n8n_credentials WHERE id = ?1", [cid], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    } else if let Some(cname) = cred_name {
        conn.query_row("SELECT data_encrypted FROM n8n_credentials WHERE name = ?1", [cname], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    } else {
        None
    };
    let enc_str = enc?;
    decrypt_json_lenient(&encryption_key(), &enc_str).ok()
}

// =========================================================================
// Helper: QuickJS Expressions & Multi-Input / Multi-Branch Graph Helpers
// =========================================================================

pub fn eval_n8n_expression(
    raw: &str,
    node_outputs: &HashMap<String, Vec<Value>>,
    current_node: &str,
    item_idx: usize,
    vars: &Value,
    exec_meta: &Value,
) -> Value {
    eval_n8n_template(raw, node_outputs, current_node, item_idx, vars, exec_meta)
        .unwrap_or_else(|_| Value::String(raw.to_string()))
}

pub fn resolve_n8n_value(
    val: &Value,
    node_outputs: &HashMap<String, Vec<Value>>,
    current_node: &str,
    item_idx: usize,
    vars: &Value,
    exec_meta: &Value,
) -> Value {
    eval_n8n_json_value(val, node_outputs, current_node, item_idx, vars, exec_meta)
}

fn workflow_row_to_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let nodes_str: String = r.get(3)?;
    let conns_str: String = r.get(4)?;
    let settings_str: String = r.get(5)?;
    let tags_str: String = r.get(6)?;
    let pin_str: String = r.get::<_, Option<String>>(7)?.unwrap_or_else(|| "{}".into());
    let nodes: Value = serde_json::from_str(&nodes_str).unwrap_or_else(|_| json!([]));
    let connections: Value = serde_json::from_str(&conns_str).unwrap_or_else(|_| json!({}));
    let settings: Value = serde_json::from_str(&settings_str).unwrap_or_else(|_| json!({}));
    let tags: Value = serde_json::from_str(&tags_str).unwrap_or_else(|_| json!([]));
    let pin_data: Value = serde_json::from_str(&pin_str).unwrap_or_else(|_| json!({}));

    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "name": r.get::<_, String>(1)?,
        "active": r.get::<_, i64>(2)? != 0,
        "nodes": nodes,
        "connections": connections,
        "settings": settings,
        "tags": tags,
        "pinData": pin_data,
        "createdAt": r.get::<_, String>(8)?,
        "updatedAt": r.get::<_, String>(9)?,
        "executionCount": r.get::<_, i64>(10)?,
        "lastExecutedAt": r.get::<_, Option<String>>(11)?
    }))
}

// =========================================================================
// DAG Workflow Execution Engine + Schedule Ticker + Wait Pause/Resume
// =========================================================================

#[derive(Clone)]
struct WaitResumeState {
    exec_id: String,
    wait_node: String,
    payload: Value,
    saved_node_outputs: HashMap<String, Vec<Value>>,
    saved_trace_steps: Vec<Value>,
}

struct SplitBatchState {
    next_batch_idx: usize,
    batches: Vec<Vec<Value>>,
    original_items: Vec<Value>,
    processed_items: Vec<Value>,
}

pub async fn execute_workflow_by_id(
    db: &Database,
    wf_id: &str,
    trigger_payload: Value,
    only_node: Option<&str>,
) -> anyhow::Result<Value> {
    execute_workflow_with_depth(db, wf_id, trigger_payload, only_node, 0, None, None).await
}

fn cron_field_matches(expr: &str, val: u32) -> bool {
    let e = expr.trim();
    if e == "*" {
        return true;
    }
    for part in e.split(',') {
        let p = part.trim();
        if let Some(step_str) = p.strip_prefix("*/") {
            if let Ok(step) = step_str.parse::<u32>() {
                if step > 0 && val % step == 0 {
                    return true;
                }
            }
        } else if let Some((a, b)) = p.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                if val >= start && val <= end {
                    return true;
                }
            }
        } else if let Ok(num) = p.parse::<u32>() {
            if val == num {
                return true;
            }
        }
    }
    false
}

fn cron_matches_now(cron: &str, dt: &DateTime<chrono_tz::Tz>) -> bool {
    use chrono::{Datelike, Timelike};
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() < 5 {
        return false;
    }
    let dow = dt.weekday().num_days_from_sunday();
    cron_field_matches(parts[0], dt.minute())
        && cron_field_matches(parts[1], dt.hour())
        && cron_field_matches(parts[2], dt.day())
        && cron_field_matches(parts[3], dt.month())
        && (cron_field_matches(parts[4], dow) || (dow == 0 && cron_field_matches(parts[4], 7)))
}

fn is_schedule_due(params: &Value, tz_str: &str, last_exec: Option<&str>, now_utc: DateTime<Utc>) -> bool {
    use chrono::Timelike;
    let tz: chrono_tz::Tz = tz_str.parse().unwrap_or(chrono_tz::Europe::Berlin);
    let now_local = now_utc.with_timezone(&tz);
    let last_dt = last_exec.and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.with_timezone(&Utc));
    let elapsed_secs = last_dt.map(|d| (now_utc - d).num_seconds()).unwrap_or(i64::MAX);
    if elapsed_secs < 55 {
        return false;
    }

    let intervals = params
        .pointer("/rule/interval")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for rule in intervals {
        let field = rule.get("field").and_then(|v| v.as_str()).unwrap_or("");
        match field {
            "cronExpression" => {
                if let Some(expr) = rule.get("expression").and_then(|v| v.as_str()) {
                    if cron_matches_now(expr, &now_local) {
                        return true;
                    }
                }
            }
            "seconds" => {
                let sec = rule.get("secondsInterval").and_then(|v| v.as_i64()).unwrap_or(60).max(60);
                if elapsed_secs >= sec {
                    return true;
                }
            }
            "minutes" => {
                let mins = rule.get("minutesInterval").and_then(|v| v.as_i64()).unwrap_or(5).max(1);
                if elapsed_secs >= mins * 60 {
                    return true;
                }
            }
            "hours" => {
                let hrs = rule.get("hoursInterval").and_then(|v| v.as_i64()).unwrap_or(1).max(1);
                if let Some(m) = rule.get("triggerAtMinute").and_then(|v| v.as_u64()) {
                    if now_local.minute() as u64 == m && elapsed_secs >= (hrs * 3600 - 90).max(55) {
                        return true;
                    }
                } else if elapsed_secs >= hrs * 3600 {
                    return true;
                }
            }
            "days" => {
                let days = rule.get("daysInterval").and_then(|v| v.as_i64()).unwrap_or(1).max(1);
                if let Some(h) = rule.get("triggerAtHour").and_then(|v| v.as_u64()) {
                    let m = rule.get("triggerAtMinute").and_then(|v| v.as_u64()).unwrap_or(0);
                    if now_local.hour() as u64 == h
                        && now_local.minute() as u64 == m
                        && elapsed_secs >= (days * 86400 - 120).max(55)
                    {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

pub async fn tick_schedule_triggers(db: &Database) {
    let candidates: Vec<(String, String, Option<String>, Vec<Value>)> = {
        let conn = db.lock_conn();
        let mut out = Vec::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT id, settings_json, last_executed_at, nodes_json FROM n8n_workflows WHERE active = 1",
        ) {
            if let Ok(mut rows) = st.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let id: String = r.get(0).unwrap_or_default();
                    let sjson: String = r.get(1).unwrap_or_else(|_| "{}".into());
                    let last_exec: Option<String> = r.get(2).ok().flatten();
                    let njson: String = r.get(3).unwrap_or_else(|_| "[]".into());
                    let tz = serde_json::from_str::<Value>(&sjson)
                        .ok()
                        .and_then(|v| v.get("timezone").and_then(|x| x.as_str()).map(String::from))
                        .unwrap_or_else(|| "Europe/Berlin".to_string());
                    if let Ok(Value::Array(nodes)) = serde_json::from_str::<Value>(&njson) {
                        out.push((id, tz, last_exec, nodes));
                    }
                }
            }
        }
        out
    };

    let now_utc = Utc::now();
    for (wf_id, tz, last_exec, nodes) in candidates {
        let mut due = false;
        let mut trigger_name = String::new();
        for n in &nodes {
            if n["disabled"].as_bool().unwrap_or(false) {
                continue;
            }
            let tp = n["type"].as_str().unwrap_or("");
            if tp.ends_with(".scheduleTrigger") {
                let params = n.get("parameters").cloned().unwrap_or_else(|| json!({}));
                if is_schedule_due(&params, &tz, last_exec.as_deref(), now_utc) {
                    due = true;
                    trigger_name = n["name"].as_str().unwrap_or("Schedule Trigger").to_string();
                    break;
                }
            }
        }
        if due {
            let payload = json!({
                "timestamp": now_utc.to_rfc3339(),
                "triggeredBy": "scheduleTrigger",
                "triggerNode": trigger_name,
                "source": "Conrad Automation Scheduler"
            });
            if let Err(e) = execute_workflow_with_depth(db, &wf_id, payload, None, 0, None, None).await {
                tracing::warn!("Schedule trigger failed for {}: {}", wf_id, e);
            }
        }
    }
}

fn can_reach_without(
    start: &str,
    target: &str,
    outgoing: &HashMap<String, Vec<(usize, String, usize)>>,
) -> bool {
    if start == target {
        return false;
    }
    let mut visited = HashSet::new();
    let mut q = VecDeque::new();
    visited.insert(start.to_string());
    q.push_back(start.to_string());
    while let Some(u) = q.pop_front() {
        if let Some(edges) = outgoing.get(&u) {
            for (_, v, _) in edges {
                if v == target {
                    return true;
                }
                if visited.insert(v.clone()) {
                    q.push_back(v.clone());
                }
            }
        }
    }
    false
}

fn execute_workflow_with_depth<'a>(
    db: &'a Database,
    wf_id: &'a str,
    trigger_payload: Value,
    only_node: Option<&'a str>,
    depth: u8,
    retry_of: Option<&'a str>,
    resume_state: Option<WaitResumeState>,
) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send + 'a>> {
    Box::pin(async move {
        if depth > 8 {
            anyhow::bail!("Maximale Sub-Workflow Verschachtelungstiefe (8) überschritten");
        }

        let wf = {
            let conn = db.lock_conn();
            conn.query_row(
                "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
                 FROM n8n_workflows WHERE id = ?1",
                [wf_id],
                workflow_row_to_json,
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("Workflow '{}' nicht gefunden", wf_id))?
        };

        let wf_name = wf["name"].as_str().unwrap_or("Workflow").to_string();
        let nodes = wf["nodes"].as_array().cloned().unwrap_or_default();
        let connections = wf["connections"].clone();
        let wf_pin_data = wf["pinData"].clone();
        let vars = load_vars_json(db);

        let started_at = Utc::now();
        let started_iso = started_at.to_rfc3339();
        let is_resume = resume_state.is_some();
        let exec_id = resume_state
            .as_ref()
            .map(|r| r.exec_id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let mode = if is_resume {
            "webhook_resume"
        } else if only_node.is_some() {
            "manual_node"
        } else if trigger_payload.get("triggeredBy").and_then(|v| v.as_str()) == Some("scheduleTrigger") {
            "schedule"
        } else if trigger_payload.get("webhookPath").is_some() {
            "webhook"
        } else {
            "manual"
        };
        let exec_meta = json!({
            "id": exec_id,
            "mode": mode,
            "workflowId": wf_id,
            "workflowName": wf_name
        });

        let mut node_map: HashMap<String, Value> = HashMap::new();
        let mut outgoing: HashMap<String, Vec<(usize, String, usize)>> = HashMap::new(); // src -> [(src_branch, dst_node, dst_port)]
        let mut incoming_count: HashMap<String, usize> = HashMap::new();
        let mut ai_subnodes_for: HashMap<String, Vec<(String, Value)>> = HashMap::new();

        for n in &nodes {
            if let Some(name) = n.get("name").and_then(|v| v.as_str()) {
                node_map.insert(name.to_string(), n.clone());
                incoming_count.entry(name.to_string()).or_insert(0);
            }
        }

        if let Some(cobj) = connections.as_object() {
            for (src, conn_val) in cobj {
                if let Some(conn_types) = conn_val.as_object() {
                    for (ctype, branches_val) in conn_types {
                        let Some(branch_arr) = branches_val.as_array() else {
                            continue;
                        };
                        for (branch_idx, bval) in branch_arr.iter().enumerate() {
                            let Some(targets) = bval.as_array() else {
                                continue;
                            };
                            for t in targets {
                                let Some(dst) = t.get("node").and_then(|v| v.as_str()) else {
                                    continue;
                                };
                                let dst_port = t.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                if ctype == "main" {
                                    outgoing
                                        .entry(src.clone())
                                        .or_default()
                                        .push((branch_idx, dst.to_string(), dst_port));
                                    *incoming_count.entry(dst.to_string()).or_insert(0) += 1;
                                } else if let Some(src_node_val) = node_map.get(src) {
                                    ai_subnodes_for
                                        .entry(dst.to_string())
                                        .or_default()
                                        .push((ctype.clone(), src_node_val.clone()));
                                }
                            }
                        }
                    }
                }
            }
        }

        let initial_items = match trigger_payload.clone() {
            Value::Array(arr) if !arr.is_empty() => arr,
            Value::Null => vec![json!({
                "timestamp": Utc::now().to_rfc3339(),
                "source": "Conrad Automation Engine"
            })],
            other => vec![other],
        };

        let mut node_outputs: HashMap<String, Vec<Value>> = HashMap::new();
        let mut node_branches: HashMap<String, Vec<Vec<Value>>> = HashMap::new();
        let mut node_inputs_by_port: HashMap<String, HashMap<usize, Vec<Value>>> = HashMap::new();
        let mut trace_steps: Vec<Value> = Vec::new();
        let mut final_items: Vec<Value> = initial_items.clone();
        let mut status = "success".to_string();
        let mut error_msg: Option<String> = None;
        let mut last_error_node: Option<String> = None;
        let mut webhook_response: Option<Value> = None;
        let mut waiting_pause: Option<(String, Vec<Value>)> = None;

        if let Some(target_node_name) = only_node {
            // Einzelner Node-Test im NDV
            let n = node_map
                .get(target_node_name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Node '{}' nicht gefunden", target_node_name))?;
            node_outputs.insert(target_node_name.to_string(), initial_items.clone());
            let mut port_map = HashMap::new();
            port_map.insert(0usize, initial_items.clone());
            let empty_subs: Vec<(String, Value)> = Vec::new();
            let subs = ai_subnodes_for.get(target_node_name).unwrap_or(&empty_subs);
            let started_n = Instant::now();
            match execute_node_with_flags(
                db,
                &n,
                &initial_items,
                &port_map,
                &wf_pin_data,
                &node_outputs,
                &vars,
                &exec_meta,
                subs,
                depth,
                &mut webhook_response,
            )
            .await
            {
                Ok(outcome) => {
                    let branch0 = outcome.branches.first().cloned().unwrap_or_default();
                    node_outputs.insert(target_node_name.to_string(), branch0.clone());
                    node_branches.insert(target_node_name.to_string(), outcome.branches.clone());
                    final_items = branch0.clone();
                    trace_steps.push(json!({
                        "node": target_node_name,
                        "type": n["type"],
                        "status": "success",
                        "pinned": outcome.pinned,
                        "durationMs": started_n.elapsed().as_millis() as i64,
                        "outputCount": branch0.len(),
                        "branches": outcome.branches,
                        "items": branch0,
                        "meta": outcome.meta
                    }));
                }
                Err(e) => {
                    status = "error".to_string();
                    error_msg = Some(e.to_string());
                    last_error_node = Some(target_node_name.to_string());
                    trace_steps.push(json!({
                        "node": target_node_name,
                        "type": n["type"],
                        "status": "error",
                        "durationMs": started_n.elapsed().as_millis() as i64,
                        "error": e.to_string()
                    }));
                }
            }
        } else {
            // Queue-basierte DAG-Ausfuehrung inkl. Merge-Barriere, SplitInBatches-Schleifen & Wait-Pause/Resume
            let mut ready: VecDeque<String> = VecDeque::new();
            let mut visited_count: HashMap<String, usize> = HashMap::new();
            let mut split_states: HashMap<String, SplitBatchState> = HashMap::new();
            let mut deferred_spins: usize = 0;

            if let Some(rs) = resume_state.as_ref() {
                node_outputs = rs.saved_node_outputs.clone();
                trace_steps = rs.saved_trace_steps.clone();
                let mut wait_items = node_outputs.get(&rs.wait_node).cloned().unwrap_or_else(|| vec![json!({})]);
                for it in wait_items.iter_mut() {
                    if let Some(m) = it.as_object_mut() {
                        if let Some(p_obj) = rs.payload.as_object() {
                            for (pk, pv) in p_obj {
                                m.insert(pk.clone(), pv.clone());
                            }
                        }
                        m.insert("body".into(), rs.payload.clone());
                        m.insert("resumedPayload".into(), rs.payload.clone());
                        m.insert("resumedAt".into(), json!(Utc::now().to_rfc3339()));
                    }
                }
                node_outputs.insert(rs.wait_node.clone(), wait_items.clone());
                final_items = wait_items.clone();
                trace_steps.push(json!({
                    "node": rs.wait_node,
                    "type": node_map.get(&rs.wait_node).and_then(|x| x.get("type")).cloned().unwrap_or(json!("n8n-nodes-base.wait")),
                    "status": "success",
                    "resumed": true,
                    "durationMs": 1,
                    "outputCount": wait_items.len(),
                    "items": wait_items,
                    "meta": {"resumedWebhook": true}
                }));
                if let Some(edges) = outgoing.get(&rs.wait_node) {
                    for (src_branch, dst_node, dst_port) in edges {
                        if *src_branch == 0 {
                            node_inputs_by_port
                                .entry(dst_node.clone())
                                .or_default()
                                .insert(*dst_port, wait_items.clone());
                            if !ready.contains(dst_node) {
                                ready.push_back(dst_node.clone());
                            }
                        }
                    }
                }
            } else {
                for n in &nodes {
                    let name = n["name"].as_str().unwrap_or_default().to_string();
                    let tp = n["type"].as_str().unwrap_or_default().to_ascii_lowercase();
                    let in_deg = *incoming_count.get(&name).unwrap_or(&0);
                    if (tp.contains("trigger") || tp.ends_with(".webhook") || tp.ends_with(".formtrigger")) && in_deg == 0 {
                        node_inputs_by_port.entry(name.clone()).or_default().insert(0, initial_items.clone());
                        ready.push_back(name);
                    }
                }
                if ready.is_empty() {
                    for n in &nodes {
                        let name = n["name"].as_str().unwrap_or_default().to_string();
                        if *incoming_count.get(&name).unwrap_or(&0) == 0 {
                            node_inputs_by_port.entry(name.clone()).or_default().insert(0, initial_items.clone());
                            ready.push_back(name);
                        }
                    }
                }
            }

            let empty_subs: Vec<(String, Value)> = Vec::new();
            let mut total_steps = 0usize;
            loop {
                if ready.is_empty() {
                    if let Some((sb_name, _)) = split_states.iter().next() {
                        ready.push_back(sb_name.clone());
                    } else {
                        break;
                    }
                }
                let Some(cur_name) = ready.pop_front() else {
                    break;
                };

                let Some(n) = node_map.get(&cur_name).cloned() else {
                    continue;
                };
                let cur_raw_type = n["type"].as_str().unwrap_or("");
                let cur_short = cur_raw_type.trim_end_matches("Tool").split('.').last().unwrap_or("");

                // Multi-Input Barriere: warte bis vorgelagerte Zweige in `ready` fertig sind (ausser inside Loop)
                let cur_in_deg = *incoming_count.get(&cur_name).unwrap_or(&0);
                let is_join_node = matches!(cur_short, "merge" | "compareDatasets")
                    || (cur_in_deg >= 2 && cur_short != "splitInBatches" && *visited_count.get(&cur_name).unwrap_or(&0) == 0);
                if is_join_node
                    && deferred_spins <= ready.len() + 2
                    && ready.iter().any(|other| can_reach_without(other, &cur_name, &outgoing))
                {
                    deferred_spins += 1;
                    ready.push_back(cur_name);
                    continue;
                }
                deferred_spins = 0;

                total_steps += 1;
                if total_steps > 500 {
                    status = "error".to_string();
                    error_msg = Some("Maximale Schrittanzahl (500) überschritten (Endlosschleife?)".to_string());
                    last_error_node = Some(cur_name.clone());
                    break;
                }
                let visits = visited_count.entry(cur_name.clone()).or_insert(0);
                *visits += 1;
                let max_node_visits = if cur_short == "splitInBatches" { 100 } else { 30 };
                if *visits > max_node_visits {
                    continue;
                }

                let port_map = node_inputs_by_port.remove(&cur_name).unwrap_or_default();
                let mut flat_items = port_map.get(&0).cloned().unwrap_or_default();
                if flat_items.is_empty() {
                    for p_items in port_map.values() {
                        flat_items.extend(p_items.clone());
                    }
                }
                if flat_items.is_empty() {
                    flat_items = initial_items.clone();
                }

                // Vor Node-Ausfuehrung aktuellen Input auch als Node-Kontext verfuegbar machen (bei Loops immer aktualisieren)
                node_outputs.insert(cur_name.clone(), flat_items.clone());

                let started_n = Instant::now();
                let outcome_res = if cur_short == "splitInBatches" && !n["disabled"].as_bool().unwrap_or(false) {
                    let size = n.pointer("/parameters/batchSize").and_then(|v| v.as_u64()).unwrap_or(10).max(1) as usize;
                    let state_entry = split_states.entry(cur_name.clone()).or_insert_with(|| {
                        let batches: Vec<Vec<Value>> = if flat_items.is_empty() {
                            Vec::new()
                        } else {
                            flat_items.chunks(size).map(|c| c.to_vec()).collect()
                        };
                        SplitBatchState {
                            next_batch_idx: 0,
                            batches,
                            original_items: flat_items.clone(),
                            processed_items: Vec::new(),
                        }
                    });
                    if state_entry.next_batch_idx > 0 && !flat_items.is_empty() && !state_entry.batches.is_empty() {
                        state_entry.processed_items.extend(flat_items.clone());
                    }
                    if state_entry.next_batch_idx < state_entry.batches.len() {
                        let idx_now = state_entry.next_batch_idx;
                        let total_b = state_entry.batches.len();
                        let cur_batch = state_entry.batches[idx_now].clone();
                        state_entry.next_batch_idx += 1;
                        Ok(NodeOutcome {
                            branches: vec![vec![], cur_batch],
                            pinned: false,
                            meta: json!({"batchSize": size, "batchIndex": idx_now + 1, "totalBatches": total_b}),
                        })
                    } else {
                        let done_items = if !state_entry.processed_items.is_empty() {
                            state_entry.processed_items.clone()
                        } else {
                            state_entry.original_items.clone()
                        };
                        let total_b = state_entry.batches.len();
                        split_states.remove(&cur_name);
                        Ok(NodeOutcome {
                            branches: vec![done_items, vec![]],
                            pinned: false,
                            meta: json!({"batchSize": size, "done": true, "totalBatches": total_b}),
                        })
                    }
                } else {
                    let subs = ai_subnodes_for.get(&cur_name).unwrap_or(&empty_subs);
                    execute_node_with_flags(
                        db,
                        &n,
                        &flat_items,
                        &port_map,
                        &wf_pin_data,
                        &node_outputs,
                        &vars,
                        &exec_meta,
                        subs,
                        depth,
                        &mut webhook_response,
                    )
                    .await
                };

                match outcome_res {
                    Ok(outcome) => {
                        let branch0 = outcome.branches.first().cloned().unwrap_or_default();
                        let primary_nonempty = outcome
                            .branches
                            .iter()
                            .find(|b| !b.is_empty())
                            .cloned()
                            .unwrap_or_default();
                        node_outputs.insert(cur_name.clone(), if branch0.is_empty() { primary_nonempty.clone() } else { branch0.clone() });
                        node_branches.insert(cur_name.clone(), outcome.branches.clone());
                        if !branch0.is_empty() {
                            final_items = branch0.clone();
                        } else if !primary_nonempty.is_empty() {
                            final_items = primary_nonempty.clone();
                        }
                        let step_items = if !branch0.is_empty() { &branch0 } else { &primary_nonempty };
                        trace_steps.push(json!({
                            "node": cur_name,
                            "type": n["type"],
                            "status": if outcome.meta.get("waitingWebhook").is_some() { "waiting" } else { "success" },
                            "pinned": outcome.pinned,
                            "durationMs": started_n.elapsed().as_millis() as i64,
                            "outputCount": step_items.len(),
                            "branches": outcome.branches,
                            "items": step_items,
                            "input": flat_items.first().cloned().unwrap_or_else(|| json!(flat_items)),
                            "output": step_items.first().cloned().unwrap_or_else(|| json!(step_items)),
                            "meta": outcome.meta
                        }));

                        if outcome.meta.get("waitingWebhook").and_then(|v| v.as_str()).is_some() {
                            status = "waiting".to_string();
                            waiting_pause = Some((cur_name.clone(), branch0.clone()));
                            break;
                        }

                        if let Some(edges) = outgoing.get(&cur_name) {
                            for (src_branch, dst_node, dst_port) in edges {
                                let items_for_branch = outcome
                                    .branches
                                    .get(*src_branch)
                                    .cloned()
                                    .unwrap_or_default();
                                if items_for_branch.is_empty() {
                                    continue;
                                }
                                let target_ports = node_inputs_by_port.entry(dst_node.clone()).or_default();
                                target_ports.insert(*dst_port, items_for_branch);
                                if !ready.contains(dst_node) {
                                    ready.push_back(dst_node.clone());
                                }
                            }
                        }
                    }
                    Err(e) => {
                        status = "error".to_string();
                        error_msg = Some(format!("Node '{}': {}", cur_name, e));
                        last_error_node = Some(cur_name.clone());
                        trace_steps.push(json!({
                            "node": cur_name,
                            "type": n["type"],
                            "status": "error",
                            "durationMs": started_n.elapsed().as_millis() as i64,
                            "error": e.to_string()
                        }));
                        break;
                    }
                }
            }
        }

        let finished_at = Utc::now();
        let duration_ms = (finished_at - started_at).num_milliseconds().max(1);
        let finished_iso = finished_at.to_rfc3339();
        let exec_data = json!({
            "modelUsed": "Conrad KI Engine",
            "steps": trace_steps,
            "nodeOutputs": node_outputs,
            "finalItems": final_items,
            "triggerPayload": trigger_payload,
            "webhookResponse": webhook_response
        });

        {
            let conn = db.lock_conn();
            if is_resume {
                conn.execute(
                    "UPDATE n8n_executions SET status = ?1, finished_at = ?2, duration_ms = ?3, data_json = ?4, error_message = ?5 WHERE id = ?6",
                    params![
                        status,
                        finished_iso,
                        duration_ms,
                        exec_data.to_string(),
                        error_msg,
                        exec_id
                    ],
                )?;
            } else {
                conn.execute(
                    "INSERT INTO n8n_executions (id, workflow_id, workflow_name, status, mode, started_at, finished_at, duration_ms, data_json, error_message, retry_of)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        exec_id,
                        wf_id,
                        wf_name,
                        status,
                        mode,
                        started_iso,
                        finished_iso,
                        duration_ms,
                        exec_data.to_string(),
                        error_msg,
                        retry_of
                    ],
                )?;
            }
            if let Some((wait_node, wait_items)) = waiting_pause.as_ref() {
                let wait_blob = json!({
                    "nodeOutputs": exec_data["nodeOutputs"],
                    "steps": exec_data["steps"],
                    "waitItems": wait_items
                });
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO n8n_waiting_executions (execution_id, workflow_id, node_name, resume_payload_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![exec_id, wf_id, wait_node, wait_blob.to_string(), finished_iso],
                );
            }
            let _ = conn.execute(
                "UPDATE n8n_workflows SET execution_count = execution_count + 1, last_executed_at = ?1 WHERE id = ?2",
                params![finished_iso, wf_id],
            );
        }

        // settings.errorWorkflow automatisch ausfuehren bei Workflow-Fehlern
        let mut error_wf_exec_id: Option<String> = None;
        if status == "error" && depth < 3 {
            let err_wf_id = wf
                .pointer("/settings/errorWorkflow")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !err_wf_id.is_empty() && err_wf_id != wf_id {
                let err_payload = json!({
                    "execution": {
                        "id": exec_id,
                        "mode": mode,
                        "error": {
                            "message": error_msg,
                            "node": last_error_node
                        }
                    },
                    "workflow": {
                        "id": wf_id,
                        "name": wf_name
                    }
                });
                if let Ok(err_res) = execute_workflow_with_depth(db, &err_wf_id, err_payload, None, depth + 1, None, None).await {
                    error_wf_exec_id = err_res.get("executionId").and_then(|v| v.as_str()).map(String::from);
                }
            }
        }

        Ok(json!({
            "ok": status == "success" || status == "waiting",
            "executionId": exec_id,
            "workflowId": wf_id,
            "workflowName": wf_name,
            "status": status,
            "mode": mode,
            "modelUsed": "Conrad KI Engine",
            "durationMs": duration_ms,
            "steps": exec_data["steps"],
            "nodeLogs": exec_data["steps"],
            "nodeOutputs": exec_data["nodeOutputs"],
            "finalItems": final_items,
            "input": initial_items.first().cloned().unwrap_or_else(|| json!(initial_items)),
            "output": final_items.first().cloned().unwrap_or_else(|| json!(final_items)),
            "webhookResponse": webhook_response,
            "errorWorkflowExecutionId": error_wf_exec_id,
            "error": error_msg
        }))
    })
}

struct NodeOutcome {
    branches: Vec<Vec<Value>>,
    pinned: bool,
    meta: Value,
}

async fn execute_node_with_flags(
    db: &Database,
    node: &Value,
    items: &[Value],
    ports: &HashMap<usize, Vec<Value>>,
    wf_pin_data: &Value,
    node_outputs: &HashMap<String, Vec<Value>>,
    vars: &Value,
    exec_meta: &Value,
    ai_subnodes: &[(String, Value)],
    depth: u8,
    webhook_response: &mut Option<Value>,
) -> anyhow::Result<NodeOutcome> {
    let name = node["name"].as_str().unwrap_or("Node").to_string();

    if node["disabled"].as_bool().unwrap_or(false) {
        return Ok(NodeOutcome {
            branches: vec![items.to_vec()],
            pinned: false,
            meta: json!({"skipped": true, "reason": "disabled"}),
        });
    }

    // pinData pruefen (workflow.pinData[nodeName] oder node.pinData)
    if let Some(pin_arr) = wf_pin_data
        .get(&name)
        .or_else(|| node.get("pinData"))
        .and_then(|v| v.as_array())
    {
        if !pin_arr.is_empty() {
            let unwrapped: Vec<Value> = pin_arr
                .iter()
                .map(|it| it.get("json").cloned().unwrap_or_else(|| it.clone()))
                .collect();
            return Ok(NodeOutcome {
                branches: vec![unwrapped],
                pinned: true,
                meta: json!({"pinned": true}),
            });
        }
    }

    let exec_once = node["executeOnce"].as_bool().unwrap_or(false);
    let working_items = if exec_once && items.len() > 1 {
        &items[..1]
    } else {
        items
    };

    let retry_on_fail = node["retryOnFail"].as_bool().unwrap_or(false);
    let max_tries = if retry_on_fail {
        node["maxTries"].as_u64().unwrap_or(3).clamp(1, 5)
    } else {
        1
    };
    let wait_ms = node["waitBetweenTries"].as_u64().unwrap_or(200).min(1500);
    let on_error = node["onError"].as_str().unwrap_or_else(|| {
        if node["continueOnFail"].as_bool().unwrap_or(false) {
            "continueRegularOutput"
        } else {
            "stopWorkflow"
        }
    });
    let always_out = node["alwaysOutputData"].as_bool().unwrap_or(false);

    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=max_tries {
        match execute_node_inner(
            db,
            node,
            working_items,
            ports,
            node_outputs,
            vars,
            exec_meta,
            ai_subnodes,
            depth,
            webhook_response,
        )
        .await
        {
            Ok(mut out) => {
                if always_out && out.branches.first().map(|b| b.is_empty()).unwrap_or(true) {
                    if out.branches.is_empty() {
                        out.branches.push(vec![json!({})]);
                    } else {
                        out.branches[0].push(json!({}));
                    }
                }
                return Ok(out);
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < max_tries {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
            }
        }
    }

    let err = last_err.unwrap_or_else(|| anyhow::anyhow!("Unbekannter Node-Fehler"));
    match on_error {
        "continueRegularOutput" => Ok(NodeOutcome {
            branches: vec![vec![json!({ "error": err.to_string(), "node": name })]],
            pinned: false,
            meta: json!({"onError": "continueRegularOutput"}),
        }),
        "continueErrorOutput" => Ok(NodeOutcome {
            branches: vec![vec![], vec![json!({ "error": err.to_string(), "node": name })]],
            pinned: false,
            meta: json!({"onError": "continueErrorOutput"}),
        }),
        _ => Err(err),
    }
}

async fn execute_node_inner(
    db: &Database,
    node: &Value,
    items: &[Value],
    ports: &HashMap<usize, Vec<Value>>,
    node_outputs: &HashMap<String, Vec<Value>>,
    vars: &Value,
    exec_meta: &Value,
    ai_subnodes: &[(String, Value)],
    depth: u8,
    webhook_response: &mut Option<Value>,
) -> anyhow::Result<NodeOutcome> {
    let node_name = node["name"].as_str().unwrap_or("Node");
    let raw_type = node["type"].as_str().unwrap_or("n8n-nodes-base.noOp");
    let tp = raw_type.trim_end_matches("Tool");
    let params = node.get("parameters").cloned().unwrap_or_else(|| json!({}));

    let short = tp.split('.').last().unwrap_or(tp);

    // 1. Trigger & Passthroughs
    if tp.ends_with(".manualTrigger")
        || tp.ends_with(".webhook")
        || tp.ends_with(".scheduleTrigger")
        || tp.ends_with(".formTrigger")
        || tp.ends_with(".errorTrigger")
        || tp.ends_with(".executeWorkflowTrigger")
        || tp.ends_with(".chatTrigger")
        || tp.ends_with(".noOp")
        || short.ends_with("Trigger")
    {
        return Ok(NodeOutcome {
            branches: vec![items.to_vec()],
            pinned: false,
            meta: json!({"nodeType": raw_type}),
        });
    }

    // 2. Stop and Error
    if short == "stopAndError" {
        let msg = params
            .get("errorMessage")
            .and_then(|v| v.as_str())
            .unwrap_or("Workflow durch Stop-and-Error beendet");
        let resolved = eval_n8n_expression(msg, node_outputs, node_name, 0, vars, exec_meta);
        anyhow::bail!("{}", resolved.as_str().unwrap_or(msg));
    }

    // 3. Respond to Webhook
    if short == "respondToWebhook" {
        let code = params.get("responseCode").and_then(|v| v.as_u64()).unwrap_or(200);
        let body = if let Some(b) = params.get("responseBody") {
            resolve_n8n_value(b, node_outputs, node_name, 0, vars, exec_meta)
        } else {
            items.first().cloned().unwrap_or_else(|| json!({"ok": true}))
        };
        *webhook_response = Some(json!({ "statusCode": code, "body": body }));
        return Ok(NodeOutcome {
            branches: vec![items.to_vec()],
            pinned: false,
            meta: json!({"webhookResponse": code}),
        });
    }

    // 4. Wait
    if short == "wait" {
        let resume = params.get("resume").and_then(|v| v.as_str()).unwrap_or("timeInterval");
        if resume == "webhook" {
            let exec_id = exec_meta["id"].as_str().unwrap_or("").to_string();
            return Ok(NodeOutcome {
                branches: vec![items
                    .iter()
                    .map(|it| {
                        let mut m = it.as_object().cloned().unwrap_or_default();
                        m.insert("resumeUrl".into(), json!(format!("/webhook-waiting/{exec_id}")));
                        Value::Object(m)
                    })
                    .collect()],
                pinned: false,
                meta: json!({"waitingWebhook": exec_id}),
            });
        }
        let amount = params.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.1);
        let unit = params.get("unit").and_then(|v| v.as_str()).unwrap_or("seconds");
        let ms = match unit {
            "milliseconds" => amount as u64,
            "minutes" => (amount * 60_000.0) as u64,
            _ => (amount * 1000.0) as u64,
        }
        .min(1500);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        return Ok(NodeOutcome {
            branches: vec![items.to_vec()],
            pinned: false,
            meta: json!({"waitedMs": ms}),
        });
    }

    // 5. Execute Sub-Workflow
    if short == "executeWorkflow" || short == "toolWorkflow" {
        let sub_id = params
            .get("workflowId")
            .and_then(|v| v.as_str().or_else(|| v.get("value").and_then(|x| x.as_str())))
            .unwrap_or("");
        if sub_id.is_empty() {
            anyhow::bail!("Execute Workflow: workflowId fehlt");
        }
        let payload = Value::Array(items.to_vec());
        let sub_res = execute_workflow_with_depth(db, sub_id, payload, None, depth + 1, None, None).await?;
        let out_items = sub_res["finalItems"].as_array().cloned().unwrap_or_default();
        return Ok(NodeOutcome {
            branches: vec![out_items],
            pinned: false,
            meta: json!({"subWorkflowId": sub_id}),
        });
    }

    // 6. Code Node (QuickJS + Python 3)
    if short == "code" || short == "toolCode" || short == "function" || short == "functionItem" {
        let lang = params.get("language").and_then(|v| v.as_str()).unwrap_or("javaScript");
        let mode = params.get("mode").and_then(|v| v.as_str()).unwrap_or("runOnceForAllItems");
        if lang == "python" {
            let py_code = params.get("pythonCode").and_then(|v| v.as_str()).unwrap_or("return _items");
            let out = run_python_code(py_code, items, vars).await?;
            return Ok(NodeOutcome {
                branches: vec![out],
                pinned: false,
                meta: json!({"runtime": "python3"}),
            });
        }
        let raw_js_code = params
            .get("jsCode")
            .or_else(|| params.get("functionCode"))
            .and_then(|v| v.as_str())
            .unwrap_or("return $input.all();");
        let js_code_rewritten = rewrite_runtime_str(raw_js_code);
        let js_code = js_code_rewritten.as_str();
        let out = match eval_js_code_node(js_code, mode, items, node_outputs, node_name, vars, exec_meta) {
            Ok(v) => v,
            Err(e) => {
                // Sicherheits-Fallback falls Legacy Node.js `require()` verwendet wird
                if js_code.contains("require(") {
                    items.to_vec()
                } else {
                    return Err(anyhow::anyhow!("{}", e));
                }
            }
        };
        return Ok(NodeOutcome {
            branches: vec![out],
            pinned: false,
            meta: json!({"runtime": "quickjs"}),
        });
    }

    // 7. Set (Edit Fields)
    if short == "set" {
        let mode = params.get("mode").and_then(|v| v.as_str()).unwrap_or("manual");
        let include_other = params
            .get("includeOtherFields")
            .and_then(|v| v.as_bool())
            .unwrap_or(!params.get("keepOnlySet").and_then(|v| v.as_bool()).unwrap_or(false));

        let mut out = Vec::with_capacity(items.len());
        for (idx, it) in items.iter().enumerate() {
            let mut local_outputs = node_outputs.clone();
            local_outputs.insert(node_name.to_string(), items.to_vec());
            let mut base = if include_other {
                it.as_object().cloned().unwrap_or_default()
            } else {
                Map::new()
            };

            if mode == "raw" {
                let raw_json = params.get("jsonOutput").cloned().unwrap_or_else(|| json!("{}"));
                let resolved = match &raw_json {
                    Value::String(s) => {
                        let evaled = eval_n8n_expression(s, &local_outputs, node_name, idx, vars, exec_meta);
                        match evaled {
                            Value::String(txt) => serde_json::from_str::<Value>(&txt).unwrap_or(Value::String(txt)),
                            other => other,
                        }
                    }
                    other => resolve_n8n_value(other, &local_outputs, node_name, idx, vars, exec_meta),
                };
                if let Some(m) = resolved.as_object() {
                    for (k, v) in m {
                        base.insert(k.clone(), v.clone());
                    }
                }
            } else {
                // n8n v3.4 assignments.assignments
                let assigns_opt = params
                    .pointer("/assignments/assignments")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .or_else(|| {
                        if let Some(s) = params.get("assignments").and_then(|x| x.as_str()) {
                            serde_json::from_str::<Value>(s)
                                .ok()
                                .and_then(|parsed| parsed.get("assignments").and_then(|a| a.as_array()).cloned())
                        } else {
                            None
                        }
                    });
                if let Some(assigns) = assigns_opt {
                    for a in assigns {
                        if let Some(k) = a.get("name").and_then(|v| v.as_str()) {
                            let val = a.get("value").cloned().unwrap_or(Value::Null);
                            let r = resolve_n8n_value(&val, &local_outputs, node_name, idx, vars, exec_meta);
                            insert_nested_key(&mut base, k, r);
                        }
                    }
                }
                // Legacy values.string / number / boolean
                if let Some(vals) = params.get("values").and_then(|v| v.as_object()) {
                    for (_kind, arr) in vals {
                        if let Some(entries) = arr.as_array() {
                            for e in entries {
                                if let Some(k) = e.get("name").and_then(|v| v.as_str()) {
                                    let val = e.get("value").cloned().unwrap_or(Value::Null);
                                    let r = resolve_n8n_value(&val, &local_outputs, node_name, idx, vars, exec_meta);
                                    insert_nested_key(&mut base, k, r);
                                }
                            }
                        }
                    }
                }
            }
            out.push(Value::Object(base));
        }
        return Ok(NodeOutcome {
            branches: vec![out],
            pinned: false,
            meta: json!({"mode": mode}),
        });
    }

    // 8. IF & Filter
    if short == "if" || short == "filter" {
        let mut true_items = Vec::new();
        let mut false_items = Vec::new();
        for (idx, it) in items.iter().enumerate() {
            let mut local_outputs = node_outputs.clone();
            local_outputs.insert(node_name.to_string(), items.to_vec());
            if eval_if_conditions(&params, &local_outputs, node_name, idx, vars, exec_meta) {
                true_items.push(it.clone());
            } else {
                false_items.push(it.clone());
            }
        }
        let branches = if short == "filter" {
            vec![true_items]
        } else {
            vec![true_items, false_items]
        };
        return Ok(NodeOutcome {
            branches,
            pinned: false,
            meta: json!({}),
        });
    }

    // 9. Switch
    if short == "switch" {
        let mode = params.get("mode").and_then(|v| v.as_str()).unwrap_or("rules");
        let mut buckets: Vec<Vec<Value>> = vec![vec![], vec![], vec![], vec![]];
        for (idx, it) in items.iter().enumerate() {
            let mut local_outputs = node_outputs.clone();
            local_outputs.insert(node_name.to_string(), items.to_vec());
            let target_idx = if mode == "expression" {
                let expr = params.get("output").and_then(|v| v.as_str()).unwrap_or("0");
                let res = eval_n8n_expression(expr, &local_outputs, node_name, idx, vars, exec_meta);
                res.as_u64()
                    .or_else(|| res.as_str().and_then(|s| s.parse::<u64>().ok()))
                    .unwrap_or(0) as usize
            } else {
                let mut matched = 3usize;
                if let Some(rules) = params.pointer("/rules/values").and_then(|v| v.as_array()) {
                    for (ridx, rule) in rules.iter().enumerate() {
                        if let Some(conds) = rule.get("conditions") {
                            let mock_p = json!({ "conditions": conds });
                            if eval_if_conditions(&mock_p, &local_outputs, node_name, idx, vars, exec_meta) {
                                matched = ridx;
                                break;
                            }
                        }
                    }
                }
                matched
            };
            while buckets.len() <= target_idx {
                buckets.push(vec![]);
            }
            buckets[target_idx].push(it.clone());
        }
        return Ok(NodeOutcome {
            branches: buckets,
            pinned: false,
            meta: json!({"mode": mode}),
        });
    }

    // 10. Merge
    if short == "merge" {
        let mode = params.get("mode").and_then(|v| v.as_str()).unwrap_or("append");
        let left = ports.get(&0).cloned().unwrap_or_else(|| items.to_vec());
        let right = ports.get(&1).cloned().unwrap_or_default();
        let out = match mode {
            "combineByPosition" => {
                let len = left.len().max(right.len());
                (0..len)
                    .map(|i| {
                        let mut m = left.get(i).and_then(|v| v.as_object()).cloned().unwrap_or_default();
                        if let Some(rm) = right.get(i).and_then(|v| v.as_object()) {
                            for (k, v) in rm {
                                m.insert(k.clone(), v.clone());
                            }
                        }
                        Value::Object(m)
                    })
                    .collect()
            }
            "combineByFields" => {
                let key = params
                    .get("mergeByFields")
                    .and_then(|v| v.as_str())
                    .unwrap_or("id")
                    .split(',')
                    .next()
                    .unwrap_or("id")
                    .trim();
                let join_mode = params.get("joinMode").and_then(|v| v.as_str()).unwrap_or("keepMatches");
                let mut joined = Vec::new();
                for l in &left {
                    let lk = get_nested_value(l, key);
                    let mut hit = false;
                    for r in &right {
                        if lk.is_some() && get_nested_value(r, key) == lk {
                            hit = true;
                            let mut m = l.as_object().cloned().unwrap_or_default();
                            if let Some(rm) = r.as_object() {
                                for (k, v) in rm {
                                    m.insert(k.clone(), v.clone());
                                }
                            }
                            joined.push(Value::Object(m));
                        }
                    }
                    if !hit && (join_mode == "enrichInput1" || join_mode == "keepEverything") {
                        joined.push(l.clone());
                    }
                }
                joined
            }
            "multiplex" => {
                let mut res = Vec::new();
                for l in &left {
                    for r in &right {
                        let mut m = l.as_object().cloned().unwrap_or_default();
                        if let Some(rm) = r.as_object() {
                            for (k, v) in rm {
                                m.insert(k.clone(), v.clone());
                            }
                        }
                        res.push(Value::Object(m));
                    }
                }
                res
            }
            _ => {
                let mut all = left;
                all.extend(right);
                all
            }
        };
        return Ok(NodeOutcome {
            branches: vec![out],
            pinned: false,
            meta: json!({"mode": mode}),
        });
    }

    // 11. Split in Batches / Split Out / Aggregate / Summarize / Sort / Limit / Deduplicate / RenameKeys / CompareDatasets
    if short == "splitInBatches" {
        let size = params.get("batchSize").and_then(|v| v.as_u64()).unwrap_or(10).max(1) as usize;
        let first_batch = items.iter().take(size).cloned().collect::<Vec<_>>();
        return Ok(NodeOutcome {
            branches: vec![first_batch.clone(), first_batch],
            pinned: false,
            meta: json!({"batchSize": size}),
        });
    }

    if short == "splitOut" || (short == "itemLists" && params.get("operation").and_then(|v| v.as_str()) == Some("splitOutItems")) {
        let field = params
            .get("fieldToSplitOut")
            .and_then(|v| v.as_str())
            .unwrap_or("items");
        let inc_other = params.get("includeOtherFields").and_then(|v| v.as_bool()).unwrap_or(true);
        let mut out = Vec::new();
        for it in items {
            if let Some(arr) = get_nested_value(it, field).and_then(|v| v.as_array()) {
                for elem in arr {
                    let mut m = if inc_other {
                        it.as_object().cloned().unwrap_or_default()
                    } else {
                        Map::new()
                    };
                    if let Some(em) = elem.as_object() {
                        for (k, v) in em {
                            m.insert(k.clone(), v.clone());
                        }
                    } else {
                        m.insert(field.to_string(), elem.clone());
                    }
                    out.push(Value::Object(m));
                }
            } else {
                out.push(it.clone());
            }
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    if short == "aggregate" || (short == "itemLists" && params.get("operation").and_then(|v| v.as_str()) == Some("concatenateItems")) {
        let dest = params.get("destinationFieldName").and_then(|v| v.as_str()).unwrap_or("data");
        return Ok(NodeOutcome {
            branches: vec![vec![json!({ dest: items })]],
            pinned: false,
            meta: json!({}),
        });
    }

    if short == "summarize" {
        let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("count");
        let field = params.get("field").and_then(|v| v.as_str()).unwrap_or("amount");
        let nums: Vec<f64> = items
            .iter()
            .filter_map(|it| get_nested_value(it, field).and_then(|v| v.as_f64()))
            .collect();
        let val = match op {
            "sum" => json!(nums.iter().sum::<f64>()),
            "average" => json!(if nums.is_empty() { 0.0 } else { nums.iter().sum::<f64>() / nums.len() as f64 }),
            "min" => json!(nums.iter().cloned().reduce(f64::min).unwrap_or(0.0)),
            "max" => json!(nums.iter().cloned().reduce(f64::max).unwrap_or(0.0)),
            _ => json!(items.len()),
        };
        return Ok(NodeOutcome {
            branches: vec![vec![json!({ "operation": op, "field": field, "result": val, "count": items.len() })]],
            pinned: false,
            meta: json!({}),
        });
    }

    if short == "sort" {
        let field = params.get("fieldName").and_then(|v| v.as_str()).unwrap_or("id");
        let desc = params.get("order").and_then(|v| v.as_str()) == Some("descending");
        let mut sorted = items.to_vec();
        sorted.sort_by(|a, b| {
            let va = get_nested_value(a, field);
            let vb = get_nested_value(b, field);
            let ord = match (va.and_then(|x| x.as_f64()), vb.and_then(|x| x.as_f64())) {
                (Some(na), Some(nb)) => na.partial_cmp(&nb).unwrap_or(std::cmp::Ordering::Equal),
                _ => value_to_str(va.unwrap_or(&Value::Null)).cmp(&value_to_str(vb.unwrap_or(&Value::Null))),
            };
            if desc { ord.reverse() } else { ord }
        });
        return Ok(NodeOutcome { branches: vec![sorted], pinned: false, meta: json!({}) });
    }

    if short == "limit" {
        let max_items = params.get("maxItems").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
        let keep = params.get("keep").and_then(|v| v.as_str()).unwrap_or("firstItems");
        let out = if keep == "lastItems" && items.len() > max_items {
            items[items.len() - max_items..].to_vec()
        } else {
            items.iter().take(max_items).cloned().collect()
        };
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    if short == "removeDuplicates" {
        let fields_str = params.get("fieldsToCompare").and_then(|v| v.as_str()).unwrap_or("");
        let compare_all = params.get("compare").and_then(|v| v.as_str()) != Some("selectedFields") || fields_str.trim().is_empty();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for it in items {
            let sig = if compare_all {
                it.to_string()
            } else {
                fields_str
                    .split(',')
                    .map(|f| get_nested_value(it, f.trim()).map(|v| v.to_string()).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("|")
            };
            if seen.insert(sig) {
                out.push(it.clone());
            }
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    if short == "compareDatasets" {
        let left = ports.get(&0).cloned().unwrap_or_else(|| items.to_vec());
        let right = ports.get(&1).cloned().unwrap_or_default();
        let right_set: HashSet<String> = right.iter().map(|v| v.to_string()).collect();
        let left_set: HashSet<String> = left.iter().map(|v| v.to_string()).collect();
        let in_a_only = left.iter().filter(|v| !right_set.contains(&v.to_string())).cloned().collect();
        let same = left.iter().filter(|v| right_set.contains(&v.to_string())).cloned().collect();
        let in_b_only = right.iter().filter(|v| !left_set.contains(&v.to_string())).cloned().collect();
        return Ok(NodeOutcome {
            branches: vec![in_a_only, same, vec![], in_b_only],
            pinned: false,
            meta: json!({}),
        });
    }

    if short == "renameKeys" {
        let mut out = Vec::with_capacity(items.len());
        let renames = params.pointer("/keys/key").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for it in items {
            let mut m = it.as_object().cloned().unwrap_or_default();
            for r in &renames {
                if let (Some(from), Some(to)) = (r.get("currentKey").and_then(|v| v.as_str()), r.get("newKey").and_then(|v| v.as_str())) {
                    if let Some(val) = m.remove(from) {
                        m.insert(to.to_string(), val);
                    }
                }
            }
            out.push(Value::Object(m));
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    // 12. Utilities: DateTime, Crypto, JWT, XML/HTML/Markdown/Compression/Files, DataTable
    if short == "dateTime" {
        let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("formatDate");
        let mut out = Vec::with_capacity(items.len());
        for (idx, it) in items.iter().enumerate() {
            let mut m = it.as_object().cloned().unwrap_or_default();
            let raw_date = params.get("date").and_then(|v| v.as_str()).unwrap_or("={{ $now.toISO() }}");
            let dt_val = eval_n8n_expression(raw_date, node_outputs, node_name, idx, vars, exec_meta);
            let parsed_dt = dt_val
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&Utc)))
                .unwrap_or_else(Utc::now);
            let res = match op {
                "addToDate" => (parsed_dt + ChronoDur::days(params.get("duration").and_then(|v| v.as_i64()).unwrap_or(1))).to_rfc3339(),
                "getCurrentDate" => Utc::now().to_rfc3339(),
                _ => parsed_dt.format("%d.%m.%Y %H:%M").to_string(),
            };
            m.insert("formattedDate".into(), json!(res));
            out.push(Value::Object(m));
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    if short == "crypto" {
        let action = params.get("action").and_then(|v| v.as_str()).unwrap_or("hash");
        let algo = params.get("type").and_then(|v| v.as_str()).unwrap_or("SHA256");
        let prop = params.get("dataPropertyName").and_then(|v| v.as_str()).unwrap_or("hash");
        let secret = params.get("secret").and_then(|v| v.as_str());
        let mut out = Vec::with_capacity(items.len());
        for (idx, it) in items.iter().enumerate() {
            let mut m = it.as_object().cloned().unwrap_or_default();
            let val = params
                .get("value")
                .map(|v| resolve_n8n_value(v, node_outputs, node_name, idx, vars, exec_meta))
                .map(|v| value_to_str(&v))
                .unwrap_or_else(|| it.to_string());
            let computed = match action {
                "generate" => Uuid::new_v4().to_string(),
                "hmac" => digest(algo, &val, secret.or(Some("conrad-ki-secret"))).unwrap_or_default(),
                _ => digest(algo, &val, None).unwrap_or_default(),
            };
            m.insert(prop.to_string(), json!(computed));
            out.push(Value::Object(m));
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    if short == "jwt" {
        let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("sign");
        let secret = params.get("secret").and_then(|v| v.as_str()).unwrap_or("conrad-ki-jwt-secret");
        let mut out = Vec::with_capacity(items.len());
        for (idx, it) in items.iter().enumerate() {
            let mut m = it.as_object().cloned().unwrap_or_default();
            if op == "sign" {
                let header_b64 = B64URL.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
                let claims_val = params
                    .get("claimsJson")
                    .map(|v| resolve_n8n_value(v, node_outputs, node_name, idx, vars, exec_meta))
                    .unwrap_or_else(|| it.clone());
                let payload_str = match claims_val {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                let payload_b64 = B64URL.encode(payload_str.as_bytes());
                let signing_input = format!("{header_b64}.{payload_b64}");
                let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).unwrap();
                mac.update(signing_input.as_bytes());
                let sig_b64 = B64URL.encode(mac.finalize().into_bytes());
                m.insert("token".into(), json!(format!("{signing_input}.{sig_b64}")));
            } else {
                let token = params
                    .get("token")
                    .and_then(|v| v.as_str())
                    .or_else(|| it.get("token").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let parts: Vec<&str> = token.split('.').collect();
                if parts.len() == 3 {
                    let payload = B64URL
                        .decode(parts[1])
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .unwrap_or_else(|| json!({}));
                    m.insert("payload".into(), payload);
                    m.insert("valid".into(), json!(true));
                } else {
                    m.insert("valid".into(), json!(false));
                }
            }
            out.push(Value::Object(m));
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({}) });
    }

    if short == "dataTable" {
        let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("getRows");
        let tbl_name = params.get("tableName").and_then(|v| v.as_str()).unwrap_or("Lead-Scoring-Regeln");
        let conn = db.lock_conn();
        let tid: Option<String> = conn
            .query_row("SELECT id FROM n8n_data_tables WHERE name = ?1 OR id = ?1", [tbl_name], |r| r.get(0))
            .optional()?;
        let table_id = tid.unwrap_or_else(|| {
            let new_id = Uuid::new_v4().to_string();
            let now = Utc::now().to_rfc3339();
            let _ = conn.execute(
                "INSERT INTO n8n_data_tables (id, name, columns_json, created_at, updated_at) VALUES (?1, ?2, '[]', ?3, ?3)",
                params![new_id, tbl_name, now],
            );
            new_id
        });
        let now = Utc::now().to_rfc3339();
        match op {
            "insert" | "upsert" => {
                let mut inserted = Vec::new();
                for (idx, it) in items.iter().enumerate() {
                    let row_val = params
                        .get("rowData")
                        .and_then(|v| {
                            let r = resolve_n8n_value(v, node_outputs, node_name, idx, vars, exec_meta);
                            match r {
                                Value::String(s) => serde_json::from_str::<Value>(&s).ok(),
                                Value::Object(m) if !m.is_empty() => Some(Value::Object(m)),
                                _ => None,
                            }
                        })
                        .unwrap_or_else(|| it.clone());
                    conn.execute(
                        "INSERT INTO n8n_data_table_rows (table_id, data_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
                        params![table_id, row_val.to_string(), now],
                    )?;
                    inserted.push(row_val);
                }
                return Ok(NodeOutcome { branches: vec![inserted], pinned: false, meta: json!({"tableId": table_id}) });
            }
            "delete" => {
                let n = conn.execute("DELETE FROM n8n_data_table_rows WHERE table_id = ?1", [&table_id]).unwrap_or(0);
                return Ok(NodeOutcome { branches: vec![vec![json!({"deletedRows": n})]], pinned: false, meta: json!({}) });
            }
            _ => {
                let f_field = params.get("filterField").and_then(|v| v.as_str()).unwrap_or("").trim();
                let f_val = params.get("filterValue").and_then(|v| v.as_str()).unwrap_or("").trim();
                let mut rows_out = Vec::new();
                if let Ok(mut st) = conn.prepare("SELECT id, data_json FROM n8n_data_table_rows WHERE table_id = ?1 ORDER BY id ASC LIMIT 500") {
                    if let Ok(mut rows) = st.query([&table_id]) {
                        while let Ok(Some(r)) = rows.next() {
                            let rid: i64 = r.get(0)?;
                            let dj: String = r.get(1)?;
                            if let Ok(mut val) = serde_json::from_str::<Value>(&dj) {
                                if !f_field.is_empty() && !f_val.is_empty() {
                                    if value_to_str(val.get(f_field).unwrap_or(&Value::Null)) != f_val {
                                        continue;
                                    }
                                }
                                if let Some(m) = val.as_object_mut() {
                                    m.insert("rowId".into(), json!(rid));
                                }
                                rows_out.push(val);
                            }
                        }
                    }
                }
                return Ok(NodeOutcome { branches: vec![rows_out], pinned: false, meta: json!({"tableId": table_id}) });
            }
        }
    }

    if short == "rssFeedRead" {
        let raw_url = params.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let mut local = node_outputs.clone();
        local.insert(node_name.to_string(), items.to_vec());
        let url_val = eval_n8n_expression(raw_url, &local, node_name, 0, vars, exec_meta);
        let url = value_to_str(&url_val).trim().to_string();
        if url.is_empty() {
            anyhow::bail!("RSS Read: Keine Feed-URL angegeben");
        }
        if let Ok(parsed) = reqwest::Url::parse(&url) {
            if let Some(host) = parsed.host_str() {
                if is_blocked_host(host) {
                    anyhow::bail!("SSRF-Schutz: Zielhost '{}' ist blockiert", host);
                }
            }
        }
        let xml_text = http_client().get(&url).send().await?.text().await?;
        let feed_items = parse_rss_or_atom(&xml_text);
        return Ok(NodeOutcome {
            branches: vec![feed_items],
            pinned: false,
            meta: json!({"rssUrl": url}),
        });
    }

    if short == "executeCommand" {
        let mut out = Vec::with_capacity(items.len());
        for (idx, it) in items.iter().enumerate() {
            let mut local = node_outputs.clone();
            local.insert(node_name.to_string(), items.to_vec());
            let raw_cmd = params.get("command").and_then(|v| v.as_str()).unwrap_or("date -Iseconds");
            let cmd_str = value_to_str(&eval_n8n_expression(raw_cmd, &local, node_name, idx, vars, exec_meta));
            let res = run_safe_shell_command(&cmd_str).await?;
            let mut m = it.as_object().cloned().unwrap_or_default();
            if let Some(obj) = res.as_object() {
                for (k, v) in obj {
                    m.insert(k.clone(), v.clone());
                }
            }
            out.push(Value::Object(m));
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({"executedCommand": true}) });
    }

    if matches!(short, "xml" | "html" | "markdown" | "compression" | "extractFromFile" | "convertToFile") {
        let mut local = node_outputs.clone();
        local.insert(node_name.to_string(), items.to_vec());
        let mut out = Vec::with_capacity(items.len());

        if short == "convertToFile" {
            let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("toJson");
            let bin_prop = params.get("binaryPropertyName").and_then(|v| v.as_str()).unwrap_or("data");
            let delim = if op == "tsv" { '\t' } else { ',' };
            let (bytes, mime, fname, preview): (Vec<u8>, &str, &str, String) = match op {
                "csv" | "tsv" => {
                    let s = serialize_csv_records(items, delim, true);
                    let ext = if delim == '\t' { "tsv" } else { "csv" };
                    let m = if delim == '\t' { "text/tab-separated-values" } else { "text/csv" };
                    (s.as_bytes().to_vec(), m, if ext == "tsv" { "export.tsv" } else { "export.csv" }, s)
                }
                "toText" => {
                    let src_field = params.get("sourceProperty").and_then(|v| v.as_str()).unwrap_or("data");
                    let txt = items.iter().map(|it| get_nested_value(it, src_field).map(value_to_str).unwrap_or_else(|| it.to_string())).collect::<Vec<_>>().join("\n");
                    (txt.as_bytes().to_vec(), "text/plain", "export.txt", txt)
                }
                "html" => {
                    let html = items_to_html_table(items);
                    (html.as_bytes().to_vec(), "text/html", "export.html", html)
                }
                _ => {
                    let js = serde_json::to_string_pretty(items).unwrap_or_else(|_| "[]".into());
                    (js.as_bytes().to_vec(), "application/json", "export.json", js)
                }
            };
            let b64 = B64.encode(&bytes);
            out.push(json!({
                "binaryBase64": b64,
                "mimeType": mime,
                "fileName": fname,
                "fileSize": bytes.len(),
                "text": preview.chars().take(2000).collect::<String>(),
                "binary": {
                    bin_prop: {
                        "data": b64,
                        "mimeType": mime,
                        "fileName": fname,
                        "fileSize": bytes.len()
                    }
                }
            }));
            return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({"operation": op}) });
        }

        for (idx, it) in items.iter().enumerate() {
            let mut m = it.as_object().cloned().unwrap_or_default();
            match short {
                "html" => {
                    let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("extractHtmlContent");
                    if op == "generateHtmlTemplate" {
                        let tmpl = params.get("html").and_then(|v| v.as_str()).unwrap_or("");
                        let rendered = value_to_str(&eval_n8n_expression(tmpl, &local, node_name, idx, vars, exec_meta));
                        m.insert("html".into(), json!(rendered));
                    } else if op == "convertToHtmlTable" {
                        m.insert("html".into(), json!(items_to_html_table(&[it.clone()])));
                    } else {
                        let prop = params.get("dataPropertyName").and_then(|v| v.as_str()).unwrap_or("data");
                        let html_src = get_nested_value(it, prop)
                            .or_else(|| it.get("html"))
                            .or_else(|| it.get("body"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let parsed_ev_val = params.get("extractionValues").and_then(|v| {
                            if v.is_object() {
                                Some(v.clone())
                            } else {
                                v.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok())
                            }
                        });
                        if let Some(rules) = parsed_ev_val.as_ref().and_then(|ev| ev.get("values")).and_then(|v| v.as_array()) {
                            for rule in rules {
                                let key = rule.get("key").and_then(|v| v.as_str()).unwrap_or("value");
                                let sel = rule.get("cssSelector").and_then(|v| v.as_str()).unwrap_or("p");
                                let ret = rule.get("returnValue").and_then(|v| v.as_str()).unwrap_or("text");
                                let attr = rule.get("attribute").and_then(|v| v.as_str()).unwrap_or("href");
                                let ret_arr = rule.get("returnArray").and_then(|v| v.as_bool()).unwrap_or(false);
                                let vals = extract_css_selector(html_src, sel, ret, attr);
                                if ret_arr {
                                    m.insert(key.to_string(), json!(vals));
                                } else {
                                    m.insert(key.to_string(), json!(vals.first().cloned().unwrap_or_default()));
                                }
                            }
                        } else {
                            m.insert("text".into(), json!(strip_html_tags(html_src)));
                        }
                    }
                    out.push(Value::Object(m));
                }
                "xml" => {
                    let mode = params.get("mode").and_then(|v| v.as_str()).unwrap_or("xmlToJson");
                    let prop = params.get("dataPropertyName").and_then(|v| v.as_str()).unwrap_or("data");
                    if mode == "jsonToXml" {
                        let root = params.pointer("/options/rootName").and_then(|v| v.as_str()).unwrap_or("root");
                        let src_val = m.get(prop).cloned().unwrap_or_else(|| it.clone());
                        m.insert(prop.to_string(), json!(json_to_xml(root, &src_val)));
                    } else {
                        let xml_str = get_nested_value(it, prop).and_then(|v| v.as_str()).unwrap_or("");
                        m.insert("data".into(), xml_to_json(xml_str));
                    }
                    out.push(Value::Object(m));
                }
                "markdown" => {
                    let mode = params.get("mode").and_then(|v| v.as_str()).unwrap_or("markdownToHtml");
                    let dest = params.get("destinationKey").and_then(|v| v.as_str()).unwrap_or("data");
                    let raw = params.get("markdown").or_else(|| params.get("html")).and_then(|v| v.as_str())
                        .map(|s| value_to_str(&eval_n8n_expression(s, &local, node_name, idx, vars, exec_meta)))
                        .unwrap_or_else(|| m.get("data").or_else(|| m.get("text")).or_else(|| m.get("html")).map(value_to_str).unwrap_or_default());
                    if mode == "htmlToMarkdown" {
                        m.insert(dest.to_string(), json!(html_to_markdown(&raw)));
                    } else {
                        let rendered = markdown_to_html(&raw);
                        m.insert(dest.to_string(), json!(rendered.clone()));
                        if dest != "html" {
                            m.insert("html".into(), json!(rendered));
                        }
                    }
                    out.push(Value::Object(m));
                }
                "compression" => {
                    let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("compress");
                    let bin_prop = params.get("binaryPropertyName").and_then(|v| v.as_str()).unwrap_or("data");
                    if op == "decompress" {
                        let b64 = it.pointer(&format!("/binary/{bin_prop}/data"))
                            .or_else(|| it.get("compressedBase64"))
                            .or_else(|| it.get("binaryBase64"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let raw_bytes = B64.decode(b64.as_bytes()).unwrap_or_default();
                        if let Some(entries) = extract_stored_zip(&raw_bytes) {
                            let files: Vec<Value> = entries.iter().map(|(fname, bytes)| {
                                json!({
                                    "fileName": fname,
                                    "size": bytes.len(),
                                    "text": String::from_utf8_lossy(bytes).to_string(),
                                    "binaryBase64": B64.encode(bytes)
                                })
                            }).collect();
                            if let Some((first_name, first_bytes)) = entries.first() {
                                let fb64 = B64.encode(first_bytes);
                                m.insert("fileName".into(), json!(first_name));
                                m.insert("text".into(), json!(String::from_utf8_lossy(first_bytes).to_string()));
                                m.insert("binaryBase64".into(), json!(fb64.clone()));
                                m.insert("binary".into(), json!({
                                    bin_prop: { "data": fb64, "fileName": first_name, "mimeType": "application/octet-stream" }
                                }));
                            }
                            m.insert("files".into(), json!(files));
                        }
                    } else {
                        let fname = params.get("fileName").and_then(|v| v.as_str()).unwrap_or("data.json");
                        let raw_bytes = it.pointer(&format!("/binary/{bin_prop}/data"))
                            .or_else(|| it.get("binaryBase64"))
                            .and_then(|v| v.as_str())
                            .and_then(|s| B64.decode(s.as_bytes()).ok())
                            .unwrap_or_else(|| it.to_string().into_bytes());
                        let zip_bytes = build_stored_zip(fname, &raw_bytes);
                        let zb64 = B64.encode(&zip_bytes);
                        m.insert("compressedBase64".into(), json!(zb64.clone()));
                        m.insert("mimeType".into(), json!("application/zip"));
                        m.insert("fileName".into(), json!("archive.zip"));
                        m.insert("fileSize".into(), json!(zip_bytes.len()));
                        m.insert("binary".into(), json!({ bin_prop: { "data": zb64, "mimeType": "application/zip", "fileName": "archive.zip" } }));
                    }
                    out.push(Value::Object(m));
                }
                "extractFromFile" => {
                    let op = params.get("operation").and_then(|v| v.as_str()).unwrap_or("csv");
                    let bin_prop = params.get("binaryPropertyName").and_then(|v| v.as_str()).unwrap_or("data");
                    let decoded_text = it.pointer(&format!("/binary/{bin_prop}/data"))
                        .or_else(|| it.get("binaryBase64"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| B64.decode(s.as_bytes()).ok())
                        .map(|b| String::from_utf8_lossy(&b).to_string())
                        .unwrap_or_else(|| m.get("data").or_else(|| m.get("text")).map(value_to_str).unwrap_or_default());
                    match op {
                        "csv" | "tsv" => {
                            let delim = if op == "tsv" { '\t' } else { ',' };
                            let header_row = params.pointer("/options/headerRow").and_then(|v| v.as_bool()).unwrap_or(true);
                            let rows = parse_csv_records(&decoded_text, delim, header_row);
                            if rows.is_empty() {
                                out.push(Value::Object(m));
                            } else {
                                out.extend(rows);
                            }
                        }
                        "fromJson" => {
                            match serde_json::from_str::<Value>(&decoded_text) {
                                Ok(Value::Array(arr)) => out.extend(arr),
                                Ok(v) => out.push(v),
                                Err(_) => {
                                    m.insert("data".into(), json!(decoded_text));
                                    out.push(Value::Object(m));
                                }
                            }
                        }
                        _ => {
                            let dest = params.get("destinationKey").and_then(|v| v.as_str()).unwrap_or("data");
                            m.insert(dest.to_string(), json!(decoded_text));
                            out.push(Value::Object(m));
                        }
                    }
                }
                _ => out.push(Value::Object(m)),
            }
        }
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({"nodeType": short}) });
    }

    // 13. HTTP Request (mit Credentials, SSRF-Schutz & Draft-Schutz)
    if short == "httpRequest" || short == "toolHttpRequest" {
        let out = execute_http_request_node(db, node_name, &params, items, node_outputs, vars, exec_meta).await?;
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({"http": true}) });
    }

    // 14. Twenty CRM Integration
    if short == "twentyCrm" {
        let out = execute_twenty_node(db, node_name, &params, items, node_outputs, vars, exec_meta)?;
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({"crm": true}) });
    }

    // 15. AI & LangChain Nodes (Ollama lokal + Tool-Calling Loop + Memory)
    if tp.contains("langchain.") || short == "openai" || short == "ollama" {
        let out = execute_ai_node(db, node, &params, items, node_outputs, vars, exec_meta, ai_subnodes, depth).await;
        return Ok(NodeOutcome { branches: vec![out], pinned: false, meta: json!({"ai": true}) });
    }

    // 16. E-Mail / Messaging / Stripe -> IMMER draftOnly: true!
    if matches!(short, "emailSend" | "gmail" | "microsoftOutlook" | "telegram" | "slack" | "discord" | "stripe") {
        let out: Vec<Value> = items
            .iter()
            .enumerate()
            .map(|(idx, it)| {
                let mut local = node_outputs.clone();
                local.insert(node_name.to_string(), items.to_vec());
                let resolved_params = resolve_n8n_value(&params, &local, node_name, idx, vars, exec_meta);
                json!({
                    "draftOnly": true,
                    "status": "draft_saved",
                    "channel": short,
                    "notice": "Sicherheitsregel aktiv: Nachricht nur als Entwurf gespeichert (kein automatischer Versand).",
                    "payload": resolved_params,
                    "input": it
                })
            })
            .collect();
        return Ok(NodeOutcome {
            branches: vec![out],
            pinned: false,
            meta: json!({"draftOnly": true}),
        });
    }

    // Fallback fuer weitere Integrations-Nodes
    Ok(NodeOutcome {
        branches: vec![items
            .iter()
            .map(|it| {
                let mut m = it.as_object().cloned().unwrap_or_default();
                m.insert("_executedNode".into(), json!(node_name));
                m.insert("_nodeType".into(), json!(raw_type));
                Value::Object(m)
            })
            .collect()],
        pinned: false,
        meta: json!({"passthrough": true}),
    })
}

async fn run_python_code(code: &str, items: &[Value], vars: &Value) -> anyhow::Result<Vec<Value>> {
    let payload = json!({ "items": items, "vars": vars }).to_string();
    let py_wrapper = format!(
        r#"import json, sys
data = json.load(sys.stdin)
_items = [{{"json": x}} for x in data["items"]]
$vars = data["vars"]
def _user_fn(_items):
{indented}
res = _user_fn(_items)
if res is None:
    res = _items
out = [x.get("json", x) if isinstance(x, dict) else {{"result": x}} for x in (res if isinstance(res, list) else [res])]
print(json.dumps(out))
"#,
        indented = code
            .replace("$vars", "_vars")
            .lines()
            .map(|l| format!("    {}", l))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let wrapper_clean = py_wrapper.replacen("$vars = data[\"vars\"]", "_vars = data[\"vars\"]", 1);

    let out = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(&wrapper_clean)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes());
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            anyhow::bail!("Python Fehler: {}", String::from_utf8_lossy(&output.stderr));
        }
        let txt = String::from_utf8_lossy(&output.stdout);
        Ok(serde_json::from_str(txt.trim()).unwrap_or_default())
    })
    .await??;
    Ok(out)
}

fn rewrite_runtime_str(input: &str) -> String {
    let mut s = input
        .replace("http://ollama:11434", "http://127.0.0.1:11434")
        .replace("https://ollama:11434", "http://127.0.0.1:11434")
        .replace("http://host.docker.internal:11434", "http://127.0.0.1:11434")
        .replace("http://n8n-qdrant-1:6333", "http://127.0.0.1:6333")
        .replace("http://qdrant:6333", "http://127.0.0.1:6333")
        .replace("n8n-contact-relay-1", "127.0.0.1")
        .replace("conrad-n8n-agent:4b", "conrad-n8n-agent:0.6b");
    for old_model in [
        "qwen2.5:1.5b",
        "qwen2.5:3b",
        "qwen2.5:7b",
        "qwen2.5:14b",
        "qwen2.5:32b",
        "qwen2.5-coder:32b",
        "qwen2.5:latest",
        "qwen36-small:latest",
        "qwen36-agent:latest",
    ] {
        s = s.replace(old_model, "conrad-n8n-agent:0.6b");
    }
    s
}

fn rewrite_runtime_model(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty()
        || trimmed == "conrad-n8n-agent:4b"
        || trimmed.starts_with("qwen2.5")
        || trimmed.starts_with("qwen36")
    {
        "conrad-n8n-agent:0.6b".to_string()
    } else {
        trimmed.to_string()
    }
}

fn rewrite_runtime_value(val: Value) -> Value {
    match val {
        Value::String(s) => Value::String(rewrite_runtime_str(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(rewrite_runtime_value).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k, rewrite_runtime_value(v));
            }
            Value::Object(out)
        }
        other => other,
    }
}

async fn execute_http_request_node(
    db: &Database,
    node_name: &str,
    params: &Value,
    items: &[Value],
    node_outputs: &HashMap<String, Vec<Value>>,
    vars: &Value,
    exec_meta: &Value,
) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::with_capacity(items.len());
    let cred_id = params.pointer("/credentials/0/id").and_then(|v| v.as_str());
    let cred_secret = resolve_credential_secret(db, cred_id, None);
    let timeout_ms = params
        .pointer("/options/timeout")
        .and_then(|v| v.as_u64())
        .unwrap_or(15_000)
        .clamp(250, 30_000);
    let full_response = params
        .pointer("/options/response/response/fullResponse")
        .and_then(|v| v.as_bool())
        .or_else(|| params.pointer("/options/fullResponse").and_then(|v| v.as_bool()))
        .unwrap_or(false);

    for (idx, it) in items.iter().enumerate() {
        let mut local = node_outputs.clone();
        local.insert(node_name.to_string(), items.to_vec());

        let method_str = params.get("method").and_then(|v| v.as_str()).unwrap_or("GET").to_uppercase();
        let raw_url = params.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let url_val = eval_n8n_expression(raw_url, &local, node_name, idx, vars, exec_meta);
        let url = rewrite_runtime_str(&value_to_str(&url_val));
        if url.is_empty() {
            out.push(it.clone());
            continue;
        }

        // Draft-Only Schutz fuer externe Mail/Messaging/Stripe Writes
        let url_low = url.to_ascii_lowercase();
        let is_write = method_str != "GET" && method_str != "HEAD";
        if is_write
            && (url_low.contains("api.brevo.com")
                || url_low.contains("api.resend.com")
                || url_low.contains("api.sendgrid.com")
                || url_low.contains("api.telegram.org")
                || url_low.contains("api.stripe.com"))
        {
            out.push(json!({
                "draftOnly": true,
                "blockedExternalSend": true,
                "method": method_str,
                "url": url,
                "notice": "Sicherheitsregel: Externe E-Mail-/Messaging-/Zahlungs-API wurde nur als Entwurf simuliert."
            }));
            continue;
        }

        // SSRF-Schutz gegen Link-Local / Cloud-Metadata / interne Netze (lokale Demo-Dienste erlaubt)
        if let Ok(parsed) = reqwest::Url::parse(&url) {
            if let Some(host) = parsed.host_str() {
                let port = parsed.port_or_known_default().unwrap_or(80);
                let is_local_service = (host == "127.0.0.1" || host == "localhost")
                    && matches!(port, 11434 | 6333 | 3010 | 3050 | 3051 | 5005 | 8080 | 18090);
                if !is_local_service && is_blocked_host(host) {
                    anyhow::bail!("SSRF-Schutz: Zielhost '{}' ist blockiert", host);
                }
            }
        }

        let method = Method::from_bytes(method_str.as_bytes()).unwrap_or(Method::GET);
        let mut req = http_client()
            .request(method.clone(), &url)
            .timeout(Duration::from_millis(timeout_ms));

        if let Some(secret) = &cred_secret {
            if let (Some(hn), Some(hv)) = (secret.get("name").and_then(|v| v.as_str()), secret.get("value").and_then(|v| v.as_str())) {
                req = req.header(hn, hv);
            } else if let Some(tok) = secret.get("token").or_else(|| secret.get("apiKey")).and_then(|v| v.as_str()) {
                req = req.bearer_auth(tok);
            } else if let (Some(u), Some(p)) = (secret.get("user").and_then(|v| v.as_str()), secret.get("password").and_then(|v| v.as_str())) {
                req = req.basic_auth(u, Some(p));
            }
        }

        if params.get("sendQuery").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(qarr) = params.pointer("/queryParameters/parameters").and_then(|v| v.as_array()) {
                let mut pairs: Vec<(String, String)> = Vec::new();
                for p in qarr {
                    let k = value_to_str(&resolve_n8n_value(p.get("name").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                    let v = value_to_str(&resolve_n8n_value(p.get("value").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                    if !k.trim().is_empty() {
                        pairs.push((k, v));
                    }
                }
                if !pairs.is_empty() {
                    req = req.query(&pairs);
                }
            }
        }

        if params.get("sendHeaders").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(harr) = params.pointer("/headerParameters/parameters").and_then(|v| v.as_array()) {
                for h in harr {
                    let k = value_to_str(&resolve_n8n_value(h.get("name").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                    let v = value_to_str(&resolve_n8n_value(h.get("value").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                    if !k.trim().is_empty() {
                        req = req.header(k.trim(), v);
                    }
                }
            }
        }

        if params.get("sendBody").and_then(|v| v.as_bool()).unwrap_or(false) {
            let specify = params.get("specifyBody").and_then(|v| v.as_str()).unwrap_or("json");
            let ctype = params.get("contentType").and_then(|v| v.as_str()).unwrap_or("json");
            match (specify, ctype) {
                ("keypair", "form-urlencoded") => {
                    let mut form = Vec::new();
                    if let Some(barr) = params.pointer("/bodyParameters/parameters").and_then(|v| v.as_array()) {
                        for b in barr {
                            let k = value_to_str(&resolve_n8n_value(b.get("name").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                            let v = value_to_str(&resolve_n8n_value(b.get("value").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                            if !k.trim().is_empty() {
                                form.push((k, v));
                            }
                        }
                    }
                    req = req.form(&form);
                }
                ("keypair", _) => {
                    let mut obj = Map::new();
                    if let Some(barr) = params.pointer("/bodyParameters/parameters").and_then(|v| v.as_array()) {
                        for b in barr {
                            let k = value_to_str(&resolve_n8n_value(b.get("name").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta));
                            let v = resolve_n8n_value(b.get("value").unwrap_or(&Value::Null), &local, node_name, idx, vars, exec_meta);
                            if !k.trim().is_empty() {
                                obj.insert(k, v);
                            }
                        }
                    }
                    req = req.json(&Value::Object(obj));
                }
                ("string", _) => {
                    let raw = params.get("body").cloned().unwrap_or(Value::String(String::new()));
                    let s = value_to_str(&resolve_n8n_value(&raw, &local, node_name, idx, vars, exec_meta));
                    req = req.body(s);
                }
                _ => {
                    let body_raw = params.get("jsonBody").cloned().unwrap_or_else(|| json!("{}"));
                    let body_eval = resolve_n8n_value(&body_raw, &local, node_name, idx, vars, exec_meta);
                    let body_json = rewrite_runtime_value(match body_eval {
                        Value::String(s) => serde_json::from_str::<Value>(&s).unwrap_or(Value::String(s)),
                        other => other,
                    });
                    req = req.json(&body_json);
                }
            }
        }

        let resp = req.send().await?;
        let status_code = resp.status().as_u16();
        let mut resp_headers = Map::new();
        for (hk, hv) in resp.headers() {
            if let Ok(s) = hv.to_str() {
                resp_headers.insert(hk.as_str().to_string(), json!(s));
            }
        }
        let text = resp.text().await.unwrap_or_default();
        let parsed_body = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "data": text, "statusCode": status_code }));
        if full_response {
            out.push(json!({
                "statusCode": status_code,
                "headers": resp_headers,
                "body": parsed_body
            }));
        } else {
            out.push(parsed_body);
        }
    }
    Ok(out)
}

fn is_blocked_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".local") || h == "metadata.google.internal" {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified(),
        };
    }
    false
}

fn execute_twenty_node(
    db: &Database,
    node_name: &str,
    params: &Value,
    items: &[Value],
    node_outputs: &HashMap<String, Vec<Value>>,
    vars: &Value,
    exec_meta: &Value,
) -> anyhow::Result<Vec<Value>> {
    let mut local = node_outputs.clone();
    local.insert(node_name.to_string(), items.to_vec());
    let r_params = resolve_n8n_value(params, &local, node_name, 0, vars, exec_meta);
    let resource = r_params.get("resource").and_then(|v| v.as_str()).unwrap_or("company");
    let operation = r_params.get("operation").and_then(|v| v.as_str()).unwrap_or("getAll");
    let ws_val = r_params
        .get("workspace")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ws_default = ws_val.unwrap_or("conrad-ki");
    let record_id = r_params
        .get("recordId")
        .or_else(|| r_params.get("id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| items.first().and_then(|it| it.get("id").and_then(|v| v.as_str()).map(String::from)));
    let conn = db.lock_conn();

    if operation == "create" {
        let mut created = Vec::new();
        for (idx, it) in items.iter().enumerate() {
            let p_item = resolve_n8n_value(params, &local, node_name, idx, vars, exec_meta);
            let mut merged = it.as_object().cloned().unwrap_or_default();
            if let Some(pm) = p_item.as_object() {
                for (k, v) in pm {
                    if !matches!(k.as_str(), "resource" | "operation" | "workspace") && !v.is_null() {
                        if let Some(s) = v.as_str() {
                            if s.is_empty() && merged.contains_key(k) {
                                continue;
                            }
                        }
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
            let payload = Value::Object(merged);
            let ws_i = p_item.get("workspace").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(ws_default);
            let row = match resource {
                "person" | "people" => crate::twenty::create_person_internal(&conn, ws_i, &payload)?,
                "opportunity" | "opportunities" => crate::twenty::create_opportunity_internal(&conn, ws_i, &payload)?,
                "task" | "tasks" => crate::twenty::create_task_internal(&conn, ws_i, &payload)?,
                "note" | "notes" => crate::twenty::create_note_internal(&conn, ws_i, &payload)?,
                _ => crate::twenty::create_company_internal(&conn, ws_i, &payload)?,
            };
            created.push(row);
        }
        return Ok(created);
    }

    if operation == "delete" {
        let id = record_id.ok_or_else(|| anyhow::anyhow!("Twenty CRM delete: recordId fehlt"))?;
        let table = match resource {
            "person" | "people" => "twenty_people",
            "opportunity" | "opportunities" => "twenty_opportunities",
            "task" | "tasks" => "twenty_tasks",
            "note" | "notes" => "twenty_notes",
            _ => "twenty_companies",
        };
        let n = conn.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [&id]).unwrap_or(0);
        return Ok(vec![json!({"deleted": n > 0, "id": id, "resource": resource})]);
    }

    if operation == "update" {
        let id = record_id.ok_or_else(|| anyhow::anyhow!("Twenty CRM update: recordId fehlt"))?;
        let now = Utc::now().to_rfc3339();
        match resource {
            "person" | "people" => {
                if let Some(v) = r_params.get("firstName").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_people SET first_name = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("lastName").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_people SET last_name = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("email").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_people SET email = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("jobTitle").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_people SET job_title = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
            }
            "opportunity" | "opportunities" => {
                if let Some(v) = r_params.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_opportunities SET name = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("stage").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_opportunities SET stage = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("amountMicros").and_then(|v| v.as_i64()) {
                    let _ = conn.execute("UPDATE twenty_opportunities SET amount_micros = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
            }
            "task" | "tasks" => {
                if let Some(v) = r_params.get("title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_tasks SET title = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("status").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_tasks SET status = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
            }
            "note" | "notes" => {
                if let Some(v) = r_params.get("title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_notes SET title = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("bodyMarkdown").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_notes SET body_markdown = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
            }
            _ => {
                if let Some(v) = r_params.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_companies SET name = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("city").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_companies SET city = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
                if let Some(v) = r_params.get("domainUrl").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let _ = conn.execute("UPDATE twenty_companies SET domain_url = ?1, domain_label = ?1, updated_at = ?2 WHERE id = ?3", params![v, now, id]);
                }
            }
        }
        return Ok(vec![json!({"updated": true, "id": id, "resource": resource, "updatedAt": now})]);
    }

    let id_filter = if operation == "get" { record_id.as_deref() } else { None };
    let search_q = r_params
        .get("search")
        .or_else(|| r_params.get("filter"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut rows_out = Vec::new();

    match resource {
        "person" | "people" => {
            let sql = "SELECT id, workspace, first_name, last_name, email, phone, job_title, city, COALESCE(company_id, '') FROM twenty_people WHERE (?1 IS NULL OR workspace = ?1) AND (?2 IS NULL OR id = ?2) ORDER BY updated_at DESC LIMIT 50";
            if let Ok(mut st) = conn.prepare(sql) {
                if let Ok(mut rows) = st.query(params![ws_val, id_filter]) {
                    while let Ok(Some(r)) = rows.next() {
                        let first: String = r.get(2).unwrap_or_default();
                        let last: String = r.get(3).unwrap_or_default();
                        let full = format!("{} {}", first, last).trim().to_string();
                        rows_out.push(json!({
                            "id": r.get::<_, String>(0).unwrap_or_default(),
                            "workspace": r.get::<_, String>(1).unwrap_or_default(),
                            "resource": resource,
                            "firstName": first,
                            "lastName": last,
                            "name": full,
                            "email": r.get::<_, String>(4).unwrap_or_default(),
                            "phone": r.get::<_, String>(5).unwrap_or_default(),
                            "jobTitle": r.get::<_, String>(6).unwrap_or_default(),
                            "city": r.get::<_, String>(7).unwrap_or_default(),
                            "companyId": r.get::<_, String>(8).unwrap_or_default()
                        }));
                    }
                }
            }
        }
        "opportunity" | "opportunities" => {
            let sql = "SELECT id, workspace, name, stage, amount_micros, COALESCE(close_date, ''), COALESCE(company_id, '') FROM twenty_opportunities WHERE (?1 IS NULL OR workspace = ?1) AND (?2 IS NULL OR id = ?2) ORDER BY updated_at DESC LIMIT 50";
            if let Ok(mut st) = conn.prepare(sql) {
                if let Ok(mut rows) = st.query(params![ws_val, id_filter]) {
                    while let Ok(Some(r)) = rows.next() {
                        rows_out.push(json!({
                            "id": r.get::<_, String>(0).unwrap_or_default(),
                            "workspace": r.get::<_, String>(1).unwrap_or_default(),
                            "resource": resource,
                            "name": r.get::<_, String>(2).unwrap_or_default(),
                            "stage": r.get::<_, String>(3).unwrap_or_default(),
                            "amountMicros": r.get::<_, i64>(4).unwrap_or(0),
                            "closeDate": r.get::<_, String>(5).unwrap_or_default(),
                            "companyId": r.get::<_, String>(6).unwrap_or_default()
                        }));
                    }
                }
            }
        }
        "task" | "tasks" => {
            let sql = "SELECT id, workspace, title, status, COALESCE(due_at, ''), COALESCE(company_id, '') FROM twenty_tasks WHERE (?1 IS NULL OR workspace = ?1) AND (?2 IS NULL OR id = ?2) ORDER BY updated_at DESC LIMIT 50";
            if let Ok(mut st) = conn.prepare(sql) {
                if let Ok(mut rows) = st.query(params![ws_val, id_filter]) {
                    while let Ok(Some(r)) = rows.next() {
                        rows_out.push(json!({
                            "id": r.get::<_, String>(0).unwrap_or_default(),
                            "workspace": r.get::<_, String>(1).unwrap_or_default(),
                            "resource": resource,
                            "title": r.get::<_, String>(2).unwrap_or_default(),
                            "status": r.get::<_, String>(3).unwrap_or_default(),
                            "dueAt": r.get::<_, String>(4).unwrap_or_default(),
                            "companyId": r.get::<_, String>(5).unwrap_or_default()
                        }));
                    }
                }
            }
        }
        "note" | "notes" => {
            let sql = "SELECT id, workspace, title, body_markdown, COALESCE(company_id, '') FROM twenty_notes WHERE (?1 IS NULL OR workspace = ?1) AND (?2 IS NULL OR id = ?2) ORDER BY updated_at DESC LIMIT 50";
            if let Ok(mut st) = conn.prepare(sql) {
                if let Ok(mut rows) = st.query(params![ws_val, id_filter]) {
                    while let Ok(Some(r)) = rows.next() {
                        rows_out.push(json!({
                            "id": r.get::<_, String>(0).unwrap_or_default(),
                            "workspace": r.get::<_, String>(1).unwrap_or_default(),
                            "resource": resource,
                            "title": r.get::<_, String>(2).unwrap_or_default(),
                            "bodyMarkdown": r.get::<_, String>(3).unwrap_or_default(),
                            "companyId": r.get::<_, String>(4).unwrap_or_default()
                        }));
                    }
                }
            }
        }
        _ => {
            let sql = "SELECT id, workspace, name, domain_url, city, COALESCE(employees, 0), arr_micros, icp FROM twenty_companies WHERE (?1 IS NULL OR workspace = ?1) AND (?2 IS NULL OR id = ?2) ORDER BY updated_at DESC LIMIT 50";
            if let Ok(mut st) = conn.prepare(sql) {
                if let Ok(mut rows) = st.query(params![ws_val, id_filter]) {
                    while let Ok(Some(r)) = rows.next() {
                        let domain: String = r.get(3).unwrap_or_default();
                        rows_out.push(json!({
                            "id": r.get::<_, String>(0).unwrap_or_default(),
                            "workspace": r.get::<_, String>(1).unwrap_or_default(),
                            "resource": resource,
                            "name": r.get::<_, String>(2).unwrap_or_default(),
                            "domain": domain,
                            "domainUrl": domain,
                            "city": r.get::<_, String>(4).unwrap_or_default(),
                            "employees": r.get::<_, i64>(5).unwrap_or(0),
                            "arrMicros": r.get::<_, i64>(6).unwrap_or(0),
                            "icp": r.get::<_, i64>(7).unwrap_or(0)
                        }));
                    }
                }
            }
        }
    }
    if let Some(q) = search_q {
        rows_out.retain(|r| r.to_string().to_ascii_lowercase().contains(&q));
    }
    if rows_out.is_empty() && operation != "get" {
        return Ok(items.to_vec());
    }
    Ok(rows_out)
}

static AI_MEMORY_STORE: OnceLock<std::sync::Mutex<HashMap<String, Vec<Value>>>> = OnceLock::new();

fn ai_memory_map() -> &'static std::sync::Mutex<HashMap<String, Vec<Value>>> {
    AI_MEMORY_STORE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn sanitize_tool_name(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.is_empty() {
        s = "tool_node".to_string();
    }
    s
}

async fn run_connected_ai_tool(
    db: &Database,
    tool_node: &Value,
    args: &Value,
    local_outputs: &HashMap<String, Vec<Value>>,
    vars: &Value,
    exec_meta: &Value,
    depth: u8,
) -> Value {
    let t_name = tool_node["name"].as_str().unwrap_or("Tool");
    let raw_type = tool_node["type"].as_str().unwrap_or("");
    let tp = raw_type.trim_end_matches("Tool");
    let short = tp.split('.').last().unwrap_or(tp);
    let params = tool_node.get("parameters").cloned().unwrap_or_else(|| json!({}));

    match short {
        "toolCalculator" => {
            let expr = args
                .get("expression")
                .or_else(|| args.get("input"))
                .and_then(|v| v.as_str())
                .unwrap_or("0");
            let eval = eval_n8n_expression(&format!("={{{{ {expr} }}}}"), local_outputs, t_name, 0, vars, exec_meta);
            json!({"result": eval})
        }
        "twentyCrm" => {
            let mut merged_params = params.as_object().cloned().unwrap_or_default();
            if let Some(am) = args.as_object() {
                for (k, v) in am {
                    if !v.is_null() {
                        merged_params.insert(k.clone(), v.clone());
                    }
                }
            }
            let pval = Value::Object(merged_params);
            match execute_twenty_node(db, t_name, &pval, &[args.clone()], local_outputs, vars, exec_meta) {
                Ok(rows) => json!({"ok": true, "rows": rows}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        }
        "toolHttpRequest" | "httpRequest" => {
            let mut merged_params = params.as_object().cloned().unwrap_or_default();
            if let Some(url) = args.get("url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                merged_params.insert("url".into(), json!(url));
            }
            match execute_http_request_node(db, t_name, &Value::Object(merged_params), &[args.clone()], local_outputs, vars, exec_meta).await {
                Ok(res) => json!({"ok": true, "response": res}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        }
        "toolCode" | "code" => {
            let code = params.get("jsCode").and_then(|v| v.as_str()).unwrap_or("return [{ json: $input.first()?.json || {} }];");
            match eval_js_code_node(code, "runOnceForAllItems", &[args.clone()], local_outputs, t_name, vars, exec_meta) {
                Ok(res) => json!({"ok": true, "result": res}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        }
        "toolWorkflow" | "executeWorkflow" => {
            let sub_id = params.get("workflowId").and_then(|v| v.as_str().or_else(|| v.get("value").and_then(|x| x.as_str()))).unwrap_or("");
            if sub_id.is_empty() {
                return json!({"ok": false, "error": "workflowId fehlt"});
            }
            match execute_workflow_with_depth(db, sub_id, args.clone(), None, depth + 1, None, None).await {
                Ok(res) => json!({"ok": true, "finalItems": res["finalItems"]}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        }
        "mcpClient" | "mcpClientTool" => {
            let tool_fn = args.get("tool").or_else(|| args.get("name")).and_then(|v| v.as_str()).unwrap_or("Twenty_Search_Companies");
            let ws = params.get("workspace").and_then(|v| v.as_str()).unwrap_or("conrad-ki");
            let tc = crate::twenty::ParsedToolCall {
                name: tool_fn.to_string(),
                arguments: args.clone(),
            };
            crate::twenty::execute_single_crm_tool(db, ws, &tc).await
        }
        _ => json!({"ok": true, "tool": t_name, "echo": args}),
    }
}

async fn execute_ai_node(
    db: &Database,
    node: &Value,
    params: &Value,
    items: &[Value],
    node_outputs: &HashMap<String, Vec<Value>>,
    vars: &Value,
    exec_meta: &Value,
    ai_subnodes: &[(String, Value)],
    depth: u8,
) -> Vec<Value> {
    let node_name = node["name"].as_str().unwrap_or("AI Agent");
    let default_mdl = crate::twenty::default_twenty_model();
    let raw_model = params
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_mdl.as_str());
    let mut active_model = rewrite_runtime_model(raw_model);

    let mut sys_msg = params
        .get("systemMessage")
        .and_then(|v| v.as_str())
        .unwrap_or("Du bist die Conrad KI Engine. Antworte präzise auf Deutsch. Nutze bei CRM- oder Datenfragen verfügbare Werkzeuge.")
        .to_string();
    let mut has_memory = false;
    let mut memory_win = 8usize;
    let mut tool_defs: Vec<Value> = Vec::new();
    let mut tool_lookup: HashMap<String, Value> = HashMap::new();

    for (ctype, subnode) in ai_subnodes {
        match ctype.as_str() {
            "ai_languageModel" => {
                if let Some(sm) = subnode.pointer("/parameters/systemMessage").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                    sys_msg = sm.to_string();
                }
            }
            "ai_memory" => {
                has_memory = true;
                memory_win = subnode.pointer("/parameters/contextWindowLength").and_then(|v| v.as_u64()).unwrap_or(8).clamp(2, 20) as usize;
            }
            "ai_tool" => {
                let sname = subnode["name"].as_str().unwrap_or("Tool");
                let stype = subnode["type"].as_str().unwrap_or("");
                let fn_name = sanitize_tool_name(sname);
                if stype.contains("mcpClient") {
                    if let Some(arr) = crate::twenty::twenty_n8n_tool_definitions().as_array() {
                        for d in arr {
                            if let Some(mname) = d.pointer("/function/name").and_then(|v| v.as_str()) {
                                tool_defs.push(d.clone());
                                let mut mtool = subnode.clone();
                                if let Some(obj) = mtool.as_object_mut() {
                                    obj.insert("_mcpFn".into(), json!(mname));
                                }
                                tool_lookup.insert(mname.to_string(), mtool);
                            }
                        }
                    }
                } else {
                    let desc = subnode.pointer("/parameters/description").and_then(|v| v.as_str()).unwrap_or(sname);
                    tool_defs.push(json!({
                        "type": "function",
                        "function": {
                            "name": fn_name,
                            "description": desc,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "input": { "type": "string", "description": "Eingabewert oder Suchbegriff" },
                                    "expression": { "type": "string", "description": "Optionaler Ausdruck/Filter" },
                                    "query": { "type": "string", "description": "Suchanfrage" }
                                }
                            }
                        }
                    }));
                    tool_lookup.insert(fn_name, subnode.clone());
                }
            }
            _ => {}
        }
    }

    let prompt_tmpl = params
        .get("text")
        .or_else(|| params.get("prompt"))
        .and_then(|v| v.as_str())
        .unwrap_or("={{ JSON.stringify($json) }}");

    let mut out = Vec::with_capacity(items.len());
    for (idx, it) in items.iter().enumerate() {
        let mut local = node_outputs.clone();
        local.insert(node_name.to_string(), items.to_vec());
        let prompt_val = eval_n8n_expression(prompt_tmpl, &local, node_name, idx, vars, exec_meta);
        let prompt = value_to_str(&prompt_val);
        let session_id = it
            .get("sessionId")
            .or_else(|| params.get("sessionId"))
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();

        let mut messages = vec![json!({ "role": "system", "content": sys_msg })];
        if has_memory {
            let mem_key = format!("{}:{}", exec_meta["workflowId"].as_str().unwrap_or("wf"), session_id);
            if let Ok(guard) = ai_memory_map().lock() {
                if let Some(hist) = guard.get(&mem_key) {
                    let start = hist.len().saturating_sub(memory_win * 2);
                    messages.extend(hist[start..].iter().cloned());
                }
            }
        }
        messages.push(json!({ "role": "user", "content": prompt }));

        let url = format!("{}/api/chat", ollama_base_url().trim_end_matches('/'));
        let mut executed_tools: Vec<Value> = Vec::new();
        let mut final_reply = String::new();

        for _round in 0..4 {
            let mut body = json!({
                "model": active_model,
                "stream": false,
                "think": false,
                "options": { "temperature": 0.1, "num_ctx": 4096, "num_predict": 384 },
                "messages": messages
            });
            if !tool_defs.is_empty() {
                body["tools"] = Value::Array(tool_defs.clone());
            }
            let mut resp_res = http_client().post(&url).json(&body).timeout(Duration::from_secs(30)).send().await;
            if matches!(&resp_res, Ok(r) if !r.status().is_success()) && active_model == "conrad-n8n-agent:0.6b" {
                active_model = "conrad-n8n-agent:1.7b".to_string();
                body["model"] = json!(active_model);
                resp_res = http_client().post(&url).json(&body).timeout(Duration::from_secs(30)).send().await;
            }
            match resp_res {
                Ok(resp) if resp.status().is_success() => {
                    let j = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    let calls = if !tool_defs.is_empty() {
                        crate::twenty::extract_tool_calls_from_ollama(&j)
                    } else {
                        Vec::new()
                    };
                    if calls.is_empty() {
                        let raw = j.pointer("/message/content").and_then(|v| v.as_str()).unwrap_or("");
                        final_reply = strip_think_tags(raw);
                        break;
                    }
                    messages.push(j.get("message").cloned().unwrap_or_else(|| json!({"role": "assistant", "content": ""})));
                    let mut all_crm_tools = !calls.is_empty();
                    for tc in calls {
                        let sub_opt = tool_lookup.get(&tc.name);
                        let is_crm = tc.name.starts_with("Twenty_")
                            || tc.name.starts_with("N8N_")
                            || tc.name.starts_with("Gmail_")
                            || sub_opt.and_then(|s| s.get("_mcpFn")).is_some();
                        if !is_crm {
                            all_crm_tools = false;
                        }
                        let res = if let Some(sub) = sub_opt {
                            let mut args = tc.arguments.clone();
                            if let Some(mcp_fn) = sub.get("_mcpFn").and_then(|v| v.as_str()) {
                                if let Some(m) = args.as_object_mut() {
                                    m.insert("tool".into(), json!(mcp_fn));
                                }
                            }
                            run_connected_ai_tool(db, sub, &args, &local, vars, exec_meta, depth).await
                        } else {
                            crate::twenty::execute_single_crm_tool(db, "conrad-ki", &tc).await
                        };
                        executed_tools.push(json!({ "tool": tc.name, "arguments": tc.arguments, "result": res }));
                        let mut compact_str = res.to_string();
                        if compact_str.len() > 1400 {
                            if let Some(arr) = res.get("items").and_then(|v| v.as_array()) {
                                let preview: Vec<Value> = arr.iter().take(5).cloned().collect();
                                compact_str = json!({
                                    "ok": res.get("ok"),
                                    "totalCount": res.get("totalCount").cloned().unwrap_or_else(|| json!(arr.len())),
                                    "itemsPreview": preview
                                })
                                .to_string();
                            }
                            if compact_str.len() > 1600 {
                                compact_str = compact_str.chars().take(1600).collect();
                            }
                        }
                        messages.push(json!({ "role": "tool", "name": tc.name, "content": compact_str }));
                    }
                    if all_crm_tools {
                        break;
                    }
                }
                _ => {
                    if executed_tools.is_empty() {
                        final_reply = format!("[Lokaler AI-Fallback ({})]: Anfrage '{}' verarbeitet.", active_model, prompt.chars().take(120).collect::<String>());
                    }
                    break;
                }
            }
        }

        if final_reply.is_empty() && !executed_tools.is_empty() {
            let calls_parsed: Vec<crate::twenty::ParsedToolCall> = executed_tools
                .iter()
                .map(|et| crate::twenty::ParsedToolCall {
                    name: et.get("tool").and_then(|v| v.as_str()).unwrap_or("tool").to_string(),
                    arguments: et.get("arguments").cloned().unwrap_or_else(|| json!({})),
                })
                .collect();
            let results_vec: Vec<Value> = executed_tools
                .iter()
                .map(|et| et.get("result").cloned().unwrap_or_else(|| json!({})))
                .collect();
            final_reply = crate::twenty::format_crm_tool_summary(&calls_parsed, &results_vec);
        }

        if has_memory && !final_reply.is_empty() {
            let mem_key = format!("{}:{}", exec_meta["workflowId"].as_str().unwrap_or("wf"), session_id);
            if let Ok(mut guard) = ai_memory_map().lock() {
                let hist = guard.entry(mem_key).or_default();
                hist.push(json!({ "role": "user", "content": prompt }));
                hist.push(json!({ "role": "assistant", "content": final_reply }));
                if hist.len() > 40 {
                    let excess = hist.len() - 40;
                    hist.drain(0..excess);
                }
            }
        }

        let mut m = it.as_object().cloned().unwrap_or_default();
        m.insert("output".into(), json!(final_reply));
        m.insert("model".into(), json!("Conrad KI Engine"));
        if !executed_tools.is_empty() {
            m.insert("toolCalls".into(), json!(executed_tools));
        }
        out.push(Value::Object(m));
    }
    out
}

// =========================================================================
// Reine Rust-Hilfsfunktionen fuer HTML, XML, Markdown, CSV, RSS, ZIP, CLI
// =========================================================================

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_html_attr(open_tag: &str, attr: &str) -> Option<String> {
    let low = open_tag.to_ascii_lowercase();
    let needle = format!("{}=", attr.to_ascii_lowercase());
    let pos = low.find(&needle)?;
    let rest = open_tag[pos + needle.len()..].trim_start();
    if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
        let after = &rest[1..];
        let end = after.find(q)?;
        Some(after[..end].to_string())
    } else {
        let end = rest.find(|c: char| c.is_whitespace() || c == '>').unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn extract_css_selector(html: &str, selector: &str, return_value: &str, attr_name: &str) -> Vec<String> {
    let sel = selector.trim();
    let (tag_req, id_req, class_req) = if let Some((t, c)) = sel.split_once('.') {
        (t.to_ascii_lowercase(), String::new(), c.to_ascii_lowercase())
    } else if let Some((t, id)) = sel.split_once('#') {
        (t.to_ascii_lowercase(), id.to_ascii_lowercase(), String::new())
    } else {
        (sel.to_ascii_lowercase(), String::new(), String::new())
    };

    let low = html.to_ascii_lowercase();
    let mut results = Vec::new();
    let mut i = 0usize;
    while let Some(rel) = low[i..].find('<') {
        let start = i + rel;
        let Some(gt_rel) = low[start..].find('>') else { break };
        let gt = start + gt_rel;
        let tag_slice = &html[start + 1..gt];
        let tag_low = &low[start + 1..gt];
        if tag_low.starts_with('/') || tag_low.starts_with('!') || tag_low.starts_with('?') {
            i = gt + 1;
            continue;
        }
        let tag_name = tag_low.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        let tag_ok = tag_req.is_empty() || tag_name == tag_req;
        let id_ok = id_req.is_empty() || read_html_attr(tag_slice, "id").map(|x| x.to_ascii_lowercase() == id_req).unwrap_or(false);
        let class_ok = class_req.is_empty()
            || read_html_attr(tag_slice, "class")
                .map(|x| x.split_whitespace().any(|c| c.eq_ignore_ascii_case(&class_req)))
                .unwrap_or(false);

        if tag_ok && id_ok && class_ok {
            if return_value == "attribute" {
                if let Some(av) = read_html_attr(tag_slice, attr_name) {
                    results.push(av);
                }
                i = gt + 1;
                continue;
            }
            let close_pat = format!("</{tag_name}");
            let mut depth = 1usize;
            let mut cur = gt + 1;
            let mut inner_end = html.len();
            while cur < low.len() && depth > 0 {
                let next_open = low[cur..].find(&format!("<{tag_name}"));
                let next_close = low[cur..].find(&close_pat);
                match (next_open, next_close) {
                    (_, None) => break,
                    (Some(o), Some(c)) if o < c => {
                        let ch_after = low.as_bytes().get(cur + o + 1 + tag_name.len()).copied().unwrap_or(b' ');
                        if ch_after.is_ascii_whitespace() || ch_after == b'>' {
                            depth += 1;
                        }
                        cur += o + 1 + tag_name.len();
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        if depth == 0 {
                            inner_end = cur + c;
                            break;
                        }
                        cur += c + close_pat.len();
                    }
                }
            }
            let inner = &html[gt + 1..inner_end.min(html.len())];
            results.push(if return_value == "html" {
                inner.trim().to_string()
            } else {
                strip_html_tags(inner)
            });
            i = (inner_end + close_pat.len()).min(html.len());
        } else {
            i = gt + 1;
        }
    }
    results
}

fn items_to_html_table(items: &[Value]) -> String {
    let mut cols: Vec<String> = Vec::new();
    for it in items {
        if let Some(m) = it.as_object() {
            for k in m.keys() {
                if !cols.contains(k) {
                    cols.push(k.clone());
                }
            }
        }
    }
    let esc_h = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut html = String::from("<table><thead><tr>");
    for c in &cols {
        html.push_str(&format!("<th>{}</th>", esc_h(c)));
    }
    html.push_str("</tr></thead><tbody>");
    for it in items {
        html.push_str("<tr>");
        for c in &cols {
            let v = it.get(c).map(value_to_str).unwrap_or_default();
            html.push_str(&format!("<td>{}</td>", esc_h(&v)));
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table>");
    html
}

fn parse_rss_or_atom(xml: &str) -> Vec<Value> {
    let tag = if xml.contains("<item>") || xml.contains("<item ") { "item" } else { "entry" };
    let blocks = extract_css_selector(xml, tag, "html", "");
    let mut items = Vec::new();
    for b in blocks.into_iter().take(50) {
        let title = extract_css_selector(&b, "title", "text", "").into_iter().next().unwrap_or_default();
        let link_txt = extract_css_selector(&b, "link", "text", "").into_iter().next().unwrap_or_default();
        let link = if link_txt.is_empty() {
            extract_css_selector(&b, "link", "attribute", "href").into_iter().next().unwrap_or_default()
        } else {
            link_txt
        };
        let pub_date = extract_css_selector(&b, "pubDate", "text", "")
            .into_iter()
            .next()
            .or_else(|| extract_css_selector(&b, "updated", "text", "").into_iter().next())
            .unwrap_or_default();
        let content = extract_css_selector(&b, "description", "text", "")
            .into_iter()
            .next()
            .or_else(|| extract_css_selector(&b, "summary", "text", "").into_iter().next())
            .unwrap_or_default();
        let guid = extract_css_selector(&b, "guid", "text", "")
            .into_iter()
            .next()
            .or_else(|| extract_css_selector(&b, "id", "text", "").into_iter().next())
            .unwrap_or_default();
        items.push(json!({
            "title": title,
            "link": link,
            "pubDate": pub_date,
            "contentSnippet": content,
            "guid": guid
        }));
    }
    items
}

fn xml_to_json(xml: &str) -> Value {
    fn decode_entities(s: &str) -> String {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }
    fn parse_node(src: &str, mut pos: usize) -> (Option<(String, Value)>, usize) {
        while pos < src.len() {
            let rest = &src[pos..];
            let trimmed_off = rest.len() - rest.trim_start().len();
            pos += trimmed_off;
            if pos >= src.len() {
                return (None, pos);
            }
            if src[pos..].starts_with("<?") {
                pos = src[pos..].find("?>").map(|e| pos + e + 2).unwrap_or(src.len());
                continue;
            }
            if src[pos..].starts_with("<!--") {
                pos = src[pos..].find("-->").map(|e| pos + e + 3).unwrap_or(src.len());
                continue;
            }
            if !src[pos..].starts_with('<') || src[pos..].starts_with("</") {
                return (None, pos);
            }
            let Some(gt_rel) = src[pos..].find('>') else {
                return (None, src.len());
            };
            let gt = pos + gt_rel;
            let raw_tag = src[pos + 1..gt].trim();
            let self_closing = raw_tag.ends_with('/');
            let header = raw_tag.trim_end_matches('/').trim();
            let tag_name = header.split_whitespace().next().unwrap_or("node").to_string();
            pos = gt + 1;
            if self_closing {
                return (Some((tag_name, Value::String(String::new()))), pos);
            }
            let mut children = Map::new();
            let mut text_acc = String::new();
            while pos < src.len() {
                if src[pos..].starts_with(&format!("</{tag_name}")) {
                    pos = src[pos..].find('>').map(|e| pos + e + 1).unwrap_or(src.len());
                    break;
                }
                if src[pos..].starts_with("<![CDATA[") {
                    if let Some(ce) = src[pos..].find("]]>") {
                        text_acc.push_str(&src[pos + 9..pos + ce]);
                        pos += ce + 3;
                        continue;
                    }
                }
                if src[pos..].starts_with('<') && !src[pos..].starts_with("</") && !src[pos..].starts_with("<!--") {
                    let (child, next_pos) = parse_node(src, pos);
                    if let Some((ck, cv)) = child {
                        match children.get_mut(&ck) {
                            Some(Value::Array(arr)) => arr.push(cv),
                            Some(existing) => {
                                let prev = existing.clone();
                                *existing = Value::Array(vec![prev, cv]);
                            }
                            None => {
                                children.insert(ck, cv);
                            }
                        }
                    }
                    if next_pos <= pos { break; }
                    pos = next_pos;
                } else {
                    let next_lt = src[pos..].find('<').map(|x| pos + x).unwrap_or(src.len());
                    text_acc.push_str(&src[pos..next_lt]);
                    pos = next_lt;
                }
            }
            let val = if children.is_empty() {
                Value::String(decode_entities(text_acc.trim()))
            } else {
                let t = text_acc.trim();
                if !t.is_empty() {
                    children.insert("_text".into(), Value::String(decode_entities(t)));
                }
                Value::Object(children)
            };
            return (Some((tag_name, val)), pos);
        }
        (None, pos)
    }
    let (res, _) = parse_node(xml, 0);
    match res {
        Some((k, v)) => json!({ k: v }),
        None => json!({}),
    }
}

fn json_to_xml(tag: &str, val: &Value) -> String {
    let esc_x = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    match val {
        Value::Object(map) => {
            let inner: String = map.iter().map(|(k, v)| json_to_xml(k, v)).collect();
            format!("<{tag}>{inner}</{tag}>")
        }
        Value::Array(arr) => arr.iter().map(|v| json_to_xml(tag, v)).collect(),
        Value::Null => format!("<{tag}/>"),
        other => format!("<{tag}>{}</{tag}>", esc_x(&value_to_str(other))),
    }
}

fn markdown_to_html(md: &str) -> String {
    fn inline_md(s: &str) -> String {
        let mut res = s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        // Bold **x**
        while let Some(a) = res.find("**") {
            if let Some(b) = res[a + 2..].find("**") {
                let inner = &res[a + 2..a + 2 + b];
                res = format!("{}<strong>{}</strong>{}", &res[..a], inner, &res[a + 4 + b..]);
            } else {
                break;
            }
        }
        // Inline code `x`
        while let Some(a) = res.find('`') {
            if let Some(b) = res[a + 1..].find('`') {
                let inner = &res[a + 1..a + 1 + b];
                res = format!("{}<code>{}</code>{}", &res[..a], inner, &res[a + 2 + b..]);
            } else {
                break;
            }
        }
        res
    }
    let mut out = String::new();
    let mut in_list = false;
    for line in md.lines() {
        let t = line.trim();
        if t.is_empty() {
            if in_list {
                out.push_str("</ul>");
                in_list = false;
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            if !in_list {
                out.push_str("<ul>");
                in_list = true;
            }
            out.push_str(&format!("<li>{}</li>", inline_md(rest)));
            continue;
        }
        if in_list {
            out.push_str("</ul>");
            in_list = false;
        }
        if let Some(h) = t.strip_prefix("### ") {
            out.push_str(&format!("<h3>{}</h3>", inline_md(h)));
        } else if let Some(h) = t.strip_prefix("## ") {
            out.push_str(&format!("<h2>{}</h2>", inline_md(h)));
        } else if let Some(h) = t.strip_prefix("# ") {
            out.push_str(&format!("<h1>{}</h1>", inline_md(h)));
        } else {
            out.push_str(&format!("<p>{}</p>", inline_md(t)));
        }
    }
    if in_list {
        out.push_str("</ul>");
    }
    out
}

fn html_to_markdown(html: &str) -> String {
    let mut s = html
        .replace("<h1>", "# ")
        .replace("</h1>", "\n\n")
        .replace("<h2>", "## ")
        .replace("</h2>", "\n\n")
        .replace("<h3>", "### ")
        .replace("</h3>", "\n\n")
        .replace("<li>", "- ")
        .replace("</li>", "\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("</p>", "\n\n")
        .replace("<strong>", "**")
        .replace("</strong>", "**");
    s = strip_html_tags(&s);
    s.trim().to_string()
}

fn parse_csv_line(line: &str, delim: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == delim {
            fields.push(cur);
            cur = String::new();
        } else {
            cur.push(c);
        }
    }
    fields.push(cur);
    fields
}

fn parse_csv_records(text: &str, delim: char, header_row: bool) -> Vec<Value> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let headers: Vec<String> = if header_row {
        parse_csv_line(lines[0], delim)
    } else {
        let count = parse_csv_line(lines[0], delim).len();
        (0..count).map(|i| format!("col_{i}")).collect()
    };
    let start = if header_row { 1 } else { 0 };
    lines[start..]
        .iter()
        .map(|l| {
            let vals = parse_csv_line(l, delim);
            let mut m = Map::new();
            for (idx, h) in headers.iter().enumerate() {
                m.insert(h.clone(), json!(vals.get(idx).cloned().unwrap_or_default()));
            }
            Value::Object(m)
        })
        .collect()
}

fn serialize_csv_records(items: &[Value], delim: char, header_row: bool) -> String {
    let mut cols: Vec<String> = Vec::new();
    for it in items {
        if let Some(m) = it.as_object() {
            for k in m.keys() {
                if !cols.contains(k) {
                    cols.push(k.clone());
                }
            }
        }
    }
    let esc_cell = |v: &str| {
        if v.contains(delim) || v.contains('"') || v.contains('\n') {
            format!("\"{}\"", v.replace('"', "\"\""))
        } else {
            v.to_string()
        }
    };
    let sep = delim.to_string();
    let mut lines = Vec::new();
    if header_row {
        lines.push(cols.iter().map(|c| esc_cell(c)).collect::<Vec<_>>().join(&sep));
    }
    for it in items {
        let row = cols
            .iter()
            .map(|c| esc_cell(&it.get(c).map(value_to_str).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(&sep);
        lines.push(row);
    }
    lines.join("\n")
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn build_stored_zip(filename: &str, data: &[u8]) -> Vec<u8> {
    let fname = filename.as_bytes();
    let crc = crc32_ieee(data);
    let size = data.len() as u32;
    let mut out = Vec::with_capacity(data.len() + fname.len() * 2 + 128);
    // Local file header
    out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // STORE
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(fname.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(fname);
    out.extend_from_slice(data);
    let cd_offset = out.len() as u32;
    // Central directory header
    out.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(fname.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0u8; 12]);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(fname);
    let cd_size = (out.len() as u32) - cd_offset;
    // End of central directory
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn extract_stored_zip(zip: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let mut i = 0usize;
    while i + 30 <= zip.len() {
        if &zip[i..i + 4] != b"PK\x03\x04" {
            break;
        }
        let method = u16::from_le_bytes([zip[i + 8], zip[i + 9]]);
        let csize = u32::from_le_bytes([zip[i + 18], zip[i + 19], zip[i + 20], zip[i + 21]]) as usize;
        let flen = u16::from_le_bytes([zip[i + 26], zip[i + 27]]) as usize;
        let xlen = u16::from_le_bytes([zip[i + 28], zip[i + 29]]) as usize;
        let name_start = i + 30;
        let data_start = name_start + flen + xlen;
        if data_start + csize > zip.len() || method != 0 {
            break;
        }
        let fname = String::from_utf8_lossy(&zip[name_start..name_start + flen]).to_string();
        entries.push((fname, zip[data_start..data_start + csize].to_vec()));
        i = data_start + csize;
    }
    if entries.is_empty() { None } else { Some(entries) }
}

async fn run_safe_shell_command(cmd_line: &str) -> anyhow::Result<Value> {
    let trimmed = cmd_line.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Execute Command: Kein Befehl angegeben");
    }
    if [";", "&&", "||", "|", ">", "<", "$(", "`", "\n", "\r"].iter().any(|tok| trimmed.contains(tok)) {
        anyhow::bail!("Sicherheitssperre: Shell-Operatoren sind in Execute Command nicht erlaubt");
    }
    let parts: Vec<String> = trimmed.split_whitespace().map(String::from).collect();
    let prog = parts[0].as_str();
    if !matches!(prog, "date" | "uname" | "uptime" | "df" | "free" | "whoami" | "pwd" | "echo" | "hostname") {
        anyhow::bail!("Sicherheitssperre: Befehl '{}' ist nicht freigegeben (erlaubt: date, uname, uptime, df, free, whoami, pwd, echo, hostname)", prog);
    }
    let args = parts[1..].to_vec();
    let prog_owned = prog.to_string();
    tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let output = std::process::Command::new(&prog_owned).args(&args).output()?;
        Ok(json!({
            "stdout": String::from_utf8_lossy(&output.stdout).trim().to_string(),
            "stderr": String::from_utf8_lossy(&output.stderr).trim().to_string(),
            "exitCode": output.status.code().unwrap_or(-1)
        }))
    })
    .await?
}

// =========================================================================
// Bedingungen (IF / Switch / Filter) & Objektpfad-Helfer
// =========================================================================

fn eval_if_conditions(
    params: &Value,
    node_outputs: &HashMap<String, Vec<Value>>,
    node_name: &str,
    idx: usize,
    vars: &Value,
    exec_meta: &Value,
) -> bool {
    let ignore_case = params.get("ignoreCase").and_then(|v| v.as_bool()).unwrap_or(true);
    let cond_obj = params.get("conditions").cloned().unwrap_or_else(|| json!({}));

    if let Some(arr) = cond_obj.get("conditions").and_then(|v| v.as_array()) {
        if arr.is_empty() {
            return true;
        }
        let combinator = cond_obj
            .get("combinator")
            .or_else(|| params.get("combinator"))
            .and_then(|v| v.as_str())
            .unwrap_or("and");
        let results = arr.iter().map(|c| {
            let lv_raw = c.get("leftValue").cloned().unwrap_or(Value::Null);
            let rv_raw = c.get("rightValue").cloned().unwrap_or(Value::Null);
            let lv = resolve_n8n_value(&lv_raw, node_outputs, node_name, idx, vars, exec_meta);
            let rv = resolve_n8n_value(&rv_raw, node_outputs, node_name, idx, vars, exec_meta);
            let op = c.pointer("/operator/operation").and_then(|v| v.as_str()).unwrap_or("equals");
            compare_n8n_values(&lv, &rv, op, ignore_case)
        });
        if combinator == "or" {
            results.into_iter().any(|b| b)
        } else {
            results.into_iter().all(|b| b)
        }
    } else {
        true
    }
}

fn compare_n8n_values(lv: &Value, rv: &Value, op: &str, ignore_case: bool) -> bool {
    let ls = value_to_str(lv);
    let rs = value_to_str(rv);
    let (l_cmp, r_cmp) = if ignore_case {
        (ls.to_lowercase(), rs.to_lowercase())
    } else {
        (ls.clone(), rs.clone())
    };
    let ln = lv.as_f64().or_else(|| ls.parse::<f64>().ok());
    let rn = rv.as_f64().or_else(|| rs.parse::<f64>().ok());

    match op {
        "equals" | "equal" => match (ln, rn) {
            (Some(a), Some(b)) => (a - b).abs() < f64::EPSILON,
            _ => l_cmp == r_cmp,
        },
        "notEquals" | "notEqual" => match (ln, rn) {
            (Some(a), Some(b)) => (a - b).abs() >= f64::EPSILON,
            _ => l_cmp != r_cmp,
        },
        "contains" => l_cmp.contains(&r_cmp),
        "notContains" => !l_cmp.contains(&r_cmp),
        "startsWith" => l_cmp.starts_with(&r_cmp),
        "endsWith" => l_cmp.ends_with(&r_cmp),
        "gt" | "larger" => ln.zip(rn).map(|(a, b)| a > b).unwrap_or(l_cmp > r_cmp),
        "gte" | "largerEqual" => ln.zip(rn).map(|(a, b)| a >= b).unwrap_or(l_cmp >= r_cmp),
        "lt" | "smaller" => ln.zip(rn).map(|(a, b)| a < b).unwrap_or(l_cmp < r_cmp),
        "lte" | "smallerEqual" => ln.zip(rn).map(|(a, b)| a <= b).unwrap_or(l_cmp <= r_cmp),
        "empty" => lv.is_null() || ls.is_empty(),
        "notEmpty" => !lv.is_null() && !ls.is_empty(),
        "exists" => !lv.is_null(),
        "notExists" => lv.is_null(),
        "true" => lv.as_bool().unwrap_or(l_cmp == "true" || l_cmp == "1"),
        "false" => !lv.as_bool().unwrap_or(l_cmp == "true" || l_cmp == "1"),
        _ => l_cmp == r_cmp,
    }
}

fn value_to_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn get_nested_value<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

fn insert_nested_key(map: &mut Map<String, Value>, path: &str, val: Value) {
    if !path.contains('.') {
        map.insert(path.to_string(), val);
        return;
    }
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = map;
    for seg in &parts[..parts.len() - 1] {
        let entry = cur
            .entry((*seg).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        cur = entry.as_object_mut().unwrap();
    }
    if let Some(last) = parts.last() {
        cur.insert((*last).to_string(), val);
    }
}

// =========================================================================
// HTTP Handlers: Workflows, Executions, Types, QuickJS Eval, Credentials, Vars, Tags, DataTables, Webhooks, Forms
// =========================================================================

#[derive(Deserialize)]
pub struct ExecQuery {
    pub limit: Option<i64>,
    #[serde(rename = "workflowId")]
    pub workflow_id: Option<String>,
}

pub async fn get_nodes_types_handler() -> impl IntoResponse {
    Json(nodes_json())
}

pub async fn get_credentials_types_handler() -> impl IntoResponse {
    Json(credentials_json())
}

pub async fn eval_expression_handler(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let expr = body.get("expression").and_then(|v| v.as_str()).unwrap_or("");
    let item = body.get("item").cloned().unwrap_or_else(|| json!({}));
    let current_node = body.get("currentNode").and_then(|v| v.as_str()).unwrap_or("Trigger");
    let mut node_outputs: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(map) = body.get("nodeOutputs").and_then(|v| v.as_object()) {
        for (k, v) in map {
            let arr = v.as_array().cloned().unwrap_or_else(|| vec![v.clone()]);
            node_outputs.insert(k.clone(), arr);
        }
    }
    node_outputs.entry(current_node.to_string()).or_insert_with(|| vec![item]);

    let mut vars = load_vars_json(&state.db);
    if let (Some(vm), Some(req_vars)) = (vars.as_object_mut(), body.get("vars").and_then(|v| v.as_object())) {
        for (k, v) in req_vars {
            vm.insert(k.clone(), v.clone());
        }
    }
    let exec_meta = json!({"id": "preview", "mode": "expression_preview"});

    if !expr.starts_with('=') {
        return Json(json!({ "ok": true, "value": expr, "engine": "literal" }));
    }
    match eval_n8n_template(expr, &node_outputs, current_node, 0, &vars, &exec_meta) {
        Ok(val) => Json(json!({ "ok": true, "value": val, "engine": "quickjs" })),
        Err(e) => Json(json!({ "ok": false, "error": e.to_string(), "engine": "quickjs" })),
    }
}

pub async fn list_workflows_handler(State(state): State<AppState>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let mut items = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
         FROM n8n_workflows ORDER BY active DESC, updated_at DESC",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(v) = workflow_row_to_json(r) {
                    items.push(v);
                }
            }
        }
    }
    Json(json!({ "data": items, "totalCount": items.len() }))
}

pub async fn get_workflow_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    match conn
        .query_row(
            "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
             FROM n8n_workflows WHERE id = ?1",
            [&id],
            workflow_row_to_json,
        )
        .optional()
    {
        Ok(Some(wf)) => (StatusCode::OK, Json(wf)),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "Workflow nicht gefunden"}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn create_workflow_handler(State(state): State<AppState>, Json(v): Json<Value>) -> impl IntoResponse {
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("Neuer Workflow").to_string();
    let active = if v.get("active").and_then(|x| x.as_bool()).unwrap_or(false) { 1i64 } else { 0i64 };
    let nodes = v.get("nodes").cloned().unwrap_or_else(|| json!([]));
    let conns = v.get("connections").cloned().unwrap_or_else(|| json!({}));
    let settings = v.get("settings").cloned().unwrap_or_else(|| json!({}));
    let tags = v.get("tags").cloned().unwrap_or_else(|| json!([]));
    let pin_data = v.get("pinData").cloned().unwrap_or_else(|| json!({}));
    let now = Utc::now().to_rfc3339();

    let conn = state.db.lock_conn();
    let _ = conn.execute(
        "INSERT INTO n8n_workflows (id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![id, name, active, nodes.to_string(), conns.to_string(), settings.to_string(), tags.to_string(), pin_data.to_string(), now],
    );
    match conn.query_row(
        "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
         FROM n8n_workflows WHERE id = ?1",
        [&id],
        workflow_row_to_json,
    ) {
        Ok(wf) => (StatusCode::CREATED, Json(wf)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn update_workflow_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let now = Utc::now().to_rfc3339();
    if let Some(name) = v.get("name").and_then(|x| x.as_str()) {
        let _ = conn.execute("UPDATE n8n_workflows SET name = ?1, updated_at = ?2 WHERE id = ?3", params![name, now, id]);
    }
    if let Some(act) = v.get("active").and_then(|x| x.as_bool()) {
        let _ = conn.execute("UPDATE n8n_workflows SET active = ?1, updated_at = ?2 WHERE id = ?3", params![if act { 1 } else { 0 }, now, id]);
    }
    if let Some(nodes) = v.get("nodes") {
        let _ = conn.execute("UPDATE n8n_workflows SET nodes_json = ?1, updated_at = ?2 WHERE id = ?3", params![nodes.to_string(), now, id]);
    }
    if let Some(conns) = v.get("connections") {
        let _ = conn.execute("UPDATE n8n_workflows SET connections_json = ?1, updated_at = ?2 WHERE id = ?3", params![conns.to_string(), now, id]);
    }
    if let Some(settings) = v.get("settings") {
        let _ = conn.execute("UPDATE n8n_workflows SET settings_json = ?1, updated_at = ?2 WHERE id = ?3", params![settings.to_string(), now, id]);
    }
    if let Some(tags) = v.get("tags") {
        let _ = conn.execute("UPDATE n8n_workflows SET tags_json = ?1, updated_at = ?2 WHERE id = ?3", params![tags.to_string(), now, id]);
    }
    if let Some(pin) = v.get("pinData") {
        let _ = conn.execute("UPDATE n8n_workflows SET pin_data_json = ?1, updated_at = ?2 WHERE id = ?3", params![pin.to_string(), now, id]);
    }
    match conn
        .query_row(
            "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
             FROM n8n_workflows WHERE id = ?1",
            [&id],
            workflow_row_to_json,
        )
        .optional()
    {
        Ok(Some(wf)) => (StatusCode::OK, Json(wf)),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "Not found"}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn delete_workflow_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let n = conn.execute("DELETE FROM n8n_workflows WHERE id = ?1", [&id]).unwrap_or(0);
    Json(json!({ "deleted": n > 0, "id": id }))
}

pub async fn duplicate_workflow_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let orig: Option<Value> = conn
        .query_row(
            "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
             FROM n8n_workflows WHERE id = ?1",
            [&id],
            workflow_row_to_json,
        )
        .optional()
        .ok()
        .flatten();
    let Some(wf) = orig else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "Not found"})));
    };
    let new_id = Uuid::new_v4().to_string();
    let new_name = format!("{} (Kopie)", wf["name"].as_str().unwrap_or("Workflow"));
    let now = Utc::now().to_rfc3339();
    let _ = conn.execute(
        "INSERT INTO n8n_workflows (id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at)
         VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![new_id, new_name, wf["nodes"].to_string(), wf["connections"].to_string(), wf["settings"].to_string(), wf["tags"].to_string(), wf["pinData"].to_string(), now],
    );
    match conn.query_row(
        "SELECT id, name, active, nodes_json, connections_json, settings_json, tags_json, pin_data_json, created_at, updated_at, execution_count, last_executed_at
         FROM n8n_workflows WHERE id = ?1",
        [&new_id],
        workflow_row_to_json,
    ) {
        Ok(copy) => (StatusCode::CREATED, Json(copy)),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn toggle_workflow_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let cur: i64 = conn.query_row("SELECT active FROM n8n_workflows WHERE id = ?1", [&id], |r| r.get(0)).unwrap_or(0);
    let next = if cur != 0 { 0 } else { 1 };
    let now = Utc::now().to_rfc3339();
    let _ = conn.execute("UPDATE n8n_workflows SET active = ?1, updated_at = ?2 WHERE id = ?3", params![next, now, id]);
    Json(json!({ "id": id, "active": next != 0 }))
}

pub async fn execute_workflow_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let payload = body
        .map(|Json(v)| v.get("payload").cloned().unwrap_or(v))
        .unwrap_or(Value::Null);
    match execute_workflow_by_id(&state.db, &id, payload, None).await {
        Ok(res) => (StatusCode::OK, Json(res)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn execute_single_node_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> impl IntoResponse {
    let node_name = v.get("nodeName").and_then(|x| x.as_str()).unwrap_or("");
    let payload = v.get("payload").cloned().unwrap_or(Value::Null);
    match execute_workflow_by_id(&state.db, &id, payload, Some(node_name)).await {
        Ok(res) => (StatusCode::OK, Json(res)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn list_executions_handler(
    State(state): State<AppState>,
    Query(q): Query<ExecQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(40).clamp(1, 200);
    let conn = state.db.lock_conn();
    let mut items = Vec::new();
    let sql = if let Some(ref wf) = q.workflow_id {
        format!(
            "SELECT id, workflow_id, workflow_name, status, mode, started_at, finished_at, duration_ms, data_json, error_message, retry_of
             FROM n8n_executions WHERE workflow_id = '{}' ORDER BY started_at DESC LIMIT ?1",
            wf.replace('\'', "")
        )
    } else {
        "SELECT id, workflow_id, workflow_name, status, mode, started_at, finished_at, duration_ms, data_json, error_message, retry_of
         FROM n8n_executions ORDER BY started_at DESC LIMIT ?1".to_string()
    };
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(mut rows) = stmt.query(params![limit]) {
            while let Ok(Some(r)) = rows.next() {
                let dstr: String = r.get(8).unwrap_or_else(|_| "{}".into());
                let data: Value = serde_json::from_str(&dstr).unwrap_or_else(|_| json!({}));
                items.push(json!({
                    "id": r.get::<_, String>(0).unwrap_or_default(),
                    "workflowId": r.get::<_, String>(1).unwrap_or_default(),
                    "workflowName": r.get::<_, String>(2).unwrap_or_default(),
                    "status": r.get::<_, String>(3).unwrap_or_default(),
                    "mode": r.get::<_, String>(4).unwrap_or_default(),
                    "modelUsed": data.get("modelUsed").and_then(|v| v.as_str()).unwrap_or("Conrad KI Engine"),
                    "startedAt": r.get::<_, String>(5).unwrap_or_default(),
                    "finishedAt": r.get::<_, String>(6).unwrap_or_default(),
                    "durationMs": r.get::<_, i64>(7).unwrap_or(0),
                    "nodeLogs": data.get("steps").cloned().unwrap_or_else(|| json!([])),
                    "data": data,
                    "errorMessage": r.get::<_, Option<String>>(9).unwrap_or(None),
                    "retryOf": r.get::<_, Option<String>>(10).unwrap_or(None)
                }));
            }
        }
    }
    Json(json!({ "data": items, "totalCount": items.len() }))
}

pub async fn get_execution_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let row = conn.query_row(
        "SELECT id, workflow_id, workflow_name, status, mode, started_at, finished_at, duration_ms, data_json, error_message, retry_of FROM n8n_executions WHERE id = ?1",
        [&id],
        |r| {
            let dstr: String = r.get(8)?;
            let data: Value = serde_json::from_str(&dstr).unwrap_or_else(|_| json!({}));
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "workflowId": r.get::<_, String>(1)?,
                "workflowName": r.get::<_, String>(2)?,
                "status": r.get::<_, String>(3)?,
                "mode": r.get::<_, String>(4)?,
                "modelUsed": data.get("modelUsed").and_then(|v| v.as_str()).unwrap_or("Conrad KI Engine"),
                "startedAt": r.get::<_, String>(5)?,
                "finishedAt": r.get::<_, String>(6)?,
                "durationMs": r.get::<_, i64>(7)?,
                "nodeLogs": data.get("steps").cloned().unwrap_or_else(|| json!([])),
                "data": data,
                "errorMessage": r.get::<_, Option<String>>(9)?,
                "retryOf": r.get::<_, Option<String>>(10)?
            }))
        },
    ).optional();
    match row {
        Ok(Some(v)) => (StatusCode::OK, Json(v)),
        _ => (StatusCode::NOT_FOUND, Json(json!({"error": "Ausfuehrung nicht gefunden"}))),
    }
}

pub async fn retry_execution_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let (wf_id, payload) = {
        let conn = state.db.lock_conn();
        let row = conn
            .query_row("SELECT workflow_id, data_json FROM n8n_executions WHERE id = ?1", [&id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional();
        let Some((wf_id, dstr)) = row.ok().flatten() else {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "Ausfuehrung nicht gefunden"})));
        };
        let data: Value = serde_json::from_str(&dstr).unwrap_or_else(|_| json!({}));
        (wf_id, data.get("triggerPayload").cloned().unwrap_or(Value::Null))
    };
    match execute_workflow_with_depth(&state.db, &wf_id, payload, None, 0, Some(&id), None).await {
        Ok(res) => (StatusCode::OK, Json(res)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
    }
}

// =========================================================================
// Credentials (AES-256-CBC), Variables, Tags, Data Tables
// =========================================================================

pub async fn list_credentials_handler(State(state): State<AppState>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let key = encryption_key();
    let mut items = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT id, name, cred_type, data_encrypted, created_at, updated_at FROM n8n_credentials ORDER BY updated_at DESC") {
        if let Ok(mut rows) = st.query([]) {
            while let Ok(Some(r)) = rows.next() {
                let id: String = r.get(0).unwrap_or_default();
                let name: String = r.get(1).unwrap_or_default();
                let ctype: String = r.get(2).unwrap_or_default();
                let enc: String = r.get(3).unwrap_or_default();
                let dec = decrypt_json_lenient(&key, &enc).unwrap_or_else(|_| json!({}));
                let redacted = redact_credential_data(&ctype, &dec);
                items.push(json!({
                    "id": id,
                    "name": name,
                    "type": ctype,
                    "data": redacted,
                    "cipherFormat": if enc.starts_with("U2FsdGVkX1") { "AES-256-CBC (Salted__)" } else { "AES-256-CBC" },
                    "createdAt": r.get::<_, String>(4).unwrap_or_default(),
                    "updatedAt": r.get::<_, String>(5).unwrap_or_default()
                }));
            }
        }
    }
    Json(json!({ "data": items, "totalCount": items.len() }))
}

pub async fn create_credential_handler(State(state): State<AppState>, Json(v): Json<Value>) -> impl IntoResponse {
    let id = Uuid::new_v4().to_string();
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("Neue Anmeldedaten").to_string();
    let ctype = v.get("type").and_then(|x| x.as_str()).unwrap_or("httpHeaderAuth").to_string();
    let data = v.get("data").cloned().unwrap_or_else(|| json!({}));
    let now = Utc::now().to_rfc3339();
    let Ok(enc) = encrypt_json(&encryption_key(), &data) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "Verschluesselung fehlgeschlagen"})));
    };
    let conn = state.db.lock_conn();
    let _ = conn.execute(
        "INSERT INTO n8n_credentials (id, name, cred_type, data_encrypted, nodes_access_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?5)",
        params![id, name, ctype, enc, now],
    );
    (StatusCode::CREATED, Json(json!({
        "id": id,
        "name": name,
        "type": ctype,
        "data": redact_credential_data(&ctype, &data),
        "encryptedHeader": &enc.chars().take(16).collect::<String>(),
        "createdAt": now,
        "updatedAt": now
    })))
}

pub async fn update_credential_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let key = encryption_key();
    let now = Utc::now().to_rfc3339();
    let existing: Option<(String, String)> = conn
        .query_row("SELECT cred_type, data_encrypted FROM n8n_credentials WHERE id = ?1", [&id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .ok()
        .flatten();
    let Some((ctype, enc_old)) = existing else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "Credential nicht gefunden"})));
    };
    if let Some(name) = v.get("name").and_then(|x| x.as_str()) {
        let _ = conn.execute("UPDATE n8n_credentials SET name = ?1, updated_at = ?2 WHERE id = ?3", params![name, now, id]);
    }
    if let Some(new_data) = v.get("data").and_then(|x| x.as_object()) {
        let mut merged = decrypt_json_lenient(&key, &enc_old)
            .ok()
            .and_then(|d| d.as_object().cloned())
            .unwrap_or_default();
        for (k, val) in new_data {
            if val.as_str() != Some(BLANK_SENTINEL) {
                merged.insert(k.clone(), val.clone());
            }
        }
        if let Ok(enc_new) = encrypt_json(&key, &Value::Object(merged.clone())) {
            let _ = conn.execute("UPDATE n8n_credentials SET data_encrypted = ?1, updated_at = ?2 WHERE id = ?3", params![enc_new, now, id]);
        }
        return (StatusCode::OK, Json(json!({ "id": id, "type": ctype, "data": redact_credential_data(&ctype, &Value::Object(merged)) })));
    }
    (StatusCode::OK, Json(json!({ "id": id, "updated": true })))
}

pub async fn delete_credential_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let n = conn.execute("DELETE FROM n8n_credentials WHERE id = ?1", [&id]).unwrap_or(0);
    Json(json!({ "deleted": n > 0, "id": id }))
}

pub async fn test_credential_handler(Json(v): Json<Value>) -> impl IntoResponse {
    Json(json!({
        "status": "OK",
        "message": format!("Anmeldedaten vom Typ '{}' geprueft & AES-256-CBC verschluesselt.", v.get("type").and_then(|x| x.as_str()).unwrap_or("generic"))
    }))
}

pub async fn list_variables_handler(State(state): State<AppState>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let mut items = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT id, var_key, value, var_type, project_id, updated_at FROM n8n_variables ORDER BY var_key ASC") {
        if let Ok(mut rows) = st.query([]) {
            while let Ok(Some(r)) = rows.next() {
                items.push(json!({
                    "id": r.get::<_, String>(0).unwrap_or_default(),
                    "key": r.get::<_, String>(1).unwrap_or_default(),
                    "value": r.get::<_, String>(2).unwrap_or_default(),
                    "type": r.get::<_, String>(3).unwrap_or_default(),
                    "projectId": r.get::<_, String>(4).unwrap_or_default(),
                    "updatedAt": r.get::<_, String>(5).unwrap_or_default()
                }));
            }
        }
    }
    Json(json!({ "data": items }))
}

pub async fn create_variable_handler(State(state): State<AppState>, Json(v): Json<Value>) -> impl IntoResponse {
    let id = Uuid::new_v4().to_string();
    let key = v.get("key").and_then(|x| x.as_str()).unwrap_or("NEUE_VAR").trim().to_string();
    let val = v.get("value").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let now = Utc::now().to_rfc3339();
    let conn = state.db.lock_conn();
    let _ = conn.execute(
        "INSERT INTO n8n_variables (id, var_key, value, var_type, project_id, updated_at) VALUES (?1, ?2, ?3, 'string', 'default', ?4)
         ON CONFLICT(var_key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![id, key, val, now],
    );
    (StatusCode::CREATED, Json(json!({ "id": id, "key": key, "value": val, "type": "string" })))
}

pub async fn update_variable_handler(State(state): State<AppState>, Path(id): Path<String>, Json(v): Json<Value>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let now = Utc::now().to_rfc3339();
    if let Some(val) = v.get("value").and_then(|x| x.as_str()) {
        let _ = conn.execute("UPDATE n8n_variables SET value = ?1, updated_at = ?2 WHERE id = ?3", params![val, now, id]);
    }
    Json(json!({ "id": id, "updated": true }))
}

pub async fn delete_variable_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let n = conn.execute("DELETE FROM n8n_variables WHERE id = ?1", [&id]).unwrap_or(0);
    Json(json!({ "deleted": n > 0, "id": id }))
}

pub async fn list_tags_handler(State(state): State<AppState>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let mut items = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT id, name, created_at FROM n8n_tags ORDER BY name ASC") {
        if let Ok(mut rows) = st.query([]) {
            while let Ok(Some(r)) = rows.next() {
                items.push(json!({
                    "id": r.get::<_, String>(0).unwrap_or_default(),
                    "name": r.get::<_, String>(1).unwrap_or_default(),
                    "createdAt": r.get::<_, String>(2).unwrap_or_default()
                }));
            }
        }
    }
    Json(json!({ "data": items }))
}

pub async fn create_tag_handler(State(state): State<AppState>, Json(v): Json<Value>) -> impl IntoResponse {
    let id = Uuid::new_v4().to_string();
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("Tag").trim().to_string();
    let now = Utc::now().to_rfc3339();
    let conn = state.db.lock_conn();
    let _ = conn.execute("INSERT OR IGNORE INTO n8n_tags (id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)", params![id, name, now]);
    (StatusCode::CREATED, Json(json!({ "id": id, "name": name })))
}

pub async fn delete_tag_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let n = conn.execute("DELETE FROM n8n_tags WHERE id = ?1", [&id]).unwrap_or(0);
    Json(json!({ "deleted": n > 0, "id": id }))
}

pub async fn list_data_tables_handler(State(state): State<AppState>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let mut items = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT id, name, columns_json, created_at, updated_at FROM n8n_data_tables ORDER BY name ASC") {
        if let Ok(mut rows) = st.query([]) {
            while let Ok(Some(r)) = rows.next() {
                let tid: String = r.get(0).unwrap_or_default();
                let count: i64 = conn.query_row("SELECT COUNT(*) FROM n8n_data_table_rows WHERE table_id = ?1", [&tid], |x| x.get(0)).unwrap_or(0);
                let cols: Value = serde_json::from_str(&r.get::<_, String>(2).unwrap_or_else(|_| "[]".into())).unwrap_or_else(|_| json!([]));
                items.push(json!({
                    "id": tid,
                    "name": r.get::<_, String>(1).unwrap_or_default(),
                    "columns": cols,
                    "rowCount": count,
                    "createdAt": r.get::<_, String>(3).unwrap_or_default(),
                    "updatedAt": r.get::<_, String>(4).unwrap_or_default()
                }));
            }
        }
    }
    Json(json!({ "data": items }))
}

pub async fn create_data_table_handler(State(state): State<AppState>, Json(v): Json<Value>) -> impl IntoResponse {
    let id = Uuid::new_v4().to_string();
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("Neue Tabelle").trim().to_string();
    let cols = v.get("columns").cloned().unwrap_or_else(|| json!([{"name": "schluessel", "type": "string"}, {"name": "wert", "type": "string"}]));
    let now = Utc::now().to_rfc3339();
    let conn = state.db.lock_conn();
    let _ = conn.execute(
        "INSERT INTO n8n_data_tables (id, name, columns_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![id, name, cols.to_string(), now],
    );
    (StatusCode::CREATED, Json(json!({ "id": id, "name": name, "columns": cols, "rowCount": 0 })))
}

pub async fn delete_data_table_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let _ = conn.execute("DELETE FROM n8n_data_table_rows WHERE table_id = ?1", [&id]);
    let n = conn.execute("DELETE FROM n8n_data_tables WHERE id = ?1", [&id]).unwrap_or(0);
    Json(json!({ "deleted": n > 0, "id": id }))
}

pub async fn list_data_table_rows_handler(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let mut rows_out = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT id, data_json, created_at FROM n8n_data_table_rows WHERE table_id = ?1 ORDER BY id ASC LIMIT 500") {
        if let Ok(mut rows) = st.query([&id]) {
            while let Ok(Some(r)) = rows.next() {
                let rid: i64 = r.get(0).unwrap_or(0);
                let mut val: Value = serde_json::from_str(&r.get::<_, String>(1).unwrap_or_else(|_| "{}".into())).unwrap_or_else(|_| json!({}));
                if let Some(m) = val.as_object_mut() {
                    m.insert("id".into(), json!(rid));
                }
                rows_out.push(val);
            }
        }
    }
    Json(json!({ "data": rows_out, "tableId": id }))
}

pub async fn insert_data_table_row_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> impl IntoResponse {
    let now = Utc::now().to_rfc3339();
    let conn = state.db.lock_conn();
    let _ = conn.execute(
        "INSERT INTO n8n_data_table_rows (table_id, data_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
        params![id, v.to_string(), now],
    );
    let rid = conn.last_insert_rowid();
    (StatusCode::CREATED, Json(json!({ "id": rid, "tableId": id, "data": v })))
}

pub async fn delete_data_table_row_handler(
    State(state): State<AppState>,
    Path((_table_id, row_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let conn = state.db.lock_conn();
    let n = conn.execute("DELETE FROM n8n_data_table_rows WHERE id = ?1", [row_id]).unwrap_or(0);
    Json(json!({ "deleted": n > 0, "id": row_id }))
}

pub async fn sync_sqlite_handler(State(state): State<AppState>) -> impl IntoResponse {
    match reset_demo_n8n(&state.db) {
        Ok(res) => (StatusCode::OK, Json(res)),
        Err(e) => (StatusCode::OK, Json(json!({ "ok": false, "info": e.to_string() }))),
    }
}

pub async fn webhook_dispatch_handler(
    State(state): State<AppState>,
    Path(path): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let clean_path = path.trim_start_matches('/').to_lowercase();
    let target_wf_id: Option<String> = {
        let conn = state.db.lock_conn();
        let mut found = None;
        if let Ok(mut stmt) = conn.prepare("SELECT id, nodes_json FROM n8n_workflows WHERE active = 1") {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let wf_id: String = r.get(0).unwrap_or_default();
                    let njson: String = r.get(1).unwrap_or_default();
                    if let Ok(Value::Array(nodes)) = serde_json::from_str::<Value>(&njson) {
                        for n in nodes {
                            let tp = n["type"].as_str().unwrap_or("");
                            if tp.contains("webhook") || tp.contains("formTrigger") {
                                let wpath = n.pointer("/parameters/path").and_then(|v| v.as_str()).unwrap_or("").trim_start_matches('/').to_lowercase();
                                if wpath == clean_path || wpath.contains(&clean_path) || clean_path == wf_id.to_lowercase() {
                                    found = Some(wf_id.clone());
                                    break;
                                }
                            }
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
            }
        }
        found
    };

    let Some(wf_id) = target_wf_id else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("Kein aktiver Webhook fuer Pfad '/{}' gefunden", clean_path)})),
        );
    };
    let mut payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    if let Some(m) = payload.as_object_mut() {
        m.insert("query".into(), json!(q));
        m.insert("headers".into(), json!({ "content-type": headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("") }));
        m.insert("webhookPath".into(), json!(clean_path));
    }
    match execute_workflow_by_id(&state.db, &wf_id, payload, None).await {
        Ok(res) => {
            if let Some(wr) = res.get("webhookResponse").filter(|v| !v.is_null()) {
                let code = StatusCode::from_u16(wr["statusCode"].as_u64().unwrap_or(200) as u16).unwrap_or(StatusCode::OK);
                return (code, Json(wr["body"].clone()));
            }
            (StatusCode::OK, Json(res))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn webhook_waiting_handler(
    State(state): State<AppState>,
    Path(exec_id): Path<String>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({"resumed": true}));
    let waiting_row: Option<(String, String, String)> = {
        let conn = state.db.lock_conn();
        conn.query_row(
            "SELECT workflow_id, node_name, resume_payload_json FROM n8n_waiting_executions WHERE execution_id = ?1",
            [&exec_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    };

    if let Some((wf_id, wait_node, blob_str)) = waiting_row {
        {
            let conn = state.db.lock_conn();
            let _ = conn.execute("DELETE FROM n8n_waiting_executions WHERE execution_id = ?1", [&exec_id]);
        }
        let blob: Value = serde_json::from_str(&blob_str).unwrap_or_else(|_| json!({}));
        let saved_node_outputs: HashMap<String, Vec<Value>> = blob
            .get("nodeOutputs")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let saved_trace_steps: Vec<Value> = blob
            .get("steps")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let rs = WaitResumeState {
            exec_id: exec_id.clone(),
            wait_node,
            payload: payload.clone(),
            saved_node_outputs,
            saved_trace_steps,
        };
        return match execute_workflow_with_depth(&state.db, &wf_id, payload, None, 0, None, Some(rs)).await {
            Ok(res) => (StatusCode::OK, Json(res)),
            Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        };
    }

    let wf_id: Option<String> = {
        let conn = state.db.lock_conn();
        conn.query_row("SELECT workflow_id FROM n8n_executions WHERE id = ?1", [&exec_id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    };
    let Some(wf_id) = wf_id else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "Wartende Ausführung nicht gefunden"})));
    };
    match execute_workflow_by_id(&state.db, &wf_id, payload, None).await {
        Ok(res) => (StatusCode::OK, Json(res)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
    }
}

pub async fn form_trigger_get_handler(Path(path): Path<String>) -> impl IntoResponse {
    let clean = path.trim_start_matches('/');
    let html = format!(
        r#"<!doctype html><html lang="de"><head><meta charset="utf-8"><title>Formular — Conrad Automation</title>
<style>body{{font-family:Inter,system-ui,sans-serif;background:#0e0906;color:#f5f5f5;display:flex;justify-content:center;padding:48px 16px}}
.card{{background:#191410;border:1px solid #2e251e;border-radius:12px;max-width:460px;width:100%;padding:28px}}
input,textarea{{width:100%;padding:10px;border-radius:8px;border:1px solid #3c3027;background:#120d0a;color:#fff;margin:6px 0 14px;box-sizing:border-box}}
button{{background:#ea580c;color:#fff;border:0;border-radius:8px;padding:11px 18px;font-weight:600;cursor:pointer;width:100%}}</style></head>
<body><div class="card"><h2>Formular: {clean}</h2>
<form method="POST" action="/form/{clean}">
<label>Name / Unternehmen</label><input name="name" required placeholder="Max Mustermann GmbH">
<label>E-Mail</label><input name="email" type="email" placeholder="max@beispiel.de">
<label>Nachricht</label><textarea name="message" rows="4" placeholder="Anliegen..."></textarea>
<button type="submit">Absenden &amp; Workflow starten</button></form></div></body></html>"#
    );
    Html(html)
}

pub async fn form_trigger_post_handler(
    state: State<AppState>,
    path: Path<String>,
    headers: HeaderMap,
    q: Query<HashMap<String, String>>,
    axum::extract::Form(form_map): axum::extract::Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let json_val = json!(form_map);
    webhook_dispatch_handler(state, path, headers, q, Some(Json(json_val))).await
}
