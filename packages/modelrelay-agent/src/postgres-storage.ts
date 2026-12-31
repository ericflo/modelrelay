/**
 * Native PostgreSQL `Storage` implementation for `@earendil-works/pi-durable`.
 *
 * Uses one fixed set of 8 PostgreSQL tables partitioned by `namespace` (the ModelRelay
 * `account_id` in multi-tenant deployments), so:
 *   - All accounts share one schema in the existing `modelrelay_server` Postgres database.
 *   - Pods run completely stateless with `readOnlyRootFilesystem: true` (zero SQLite files).
 *   - Everlasting sessions are automatically covered by Postgres backups (`pg_dump`).
 *
 * Validated against `@earendil-works/pi-durable/testing`'s `createStorageConformance()` suite.
 */

import type { Context } from "@earendil-works/chord/context";
import { apply, type Op } from "@earendil-works/chord/delta";
import type { JsonValue } from "@earendil-works/chord/json";
import {
  CompactionEntry,
  StorageRequestError,
  type CommitResult,
  type ConversationId,
  type ConversationQuery,
  type ConversationRecord,
  type Cursor,
  type DocumentAddress,
  type DocumentContent,
  type DocumentCopySource,
  type DocumentCreate,
  type DocumentId,
  type DocumentPoint,
  type DocumentQuery,
  type DocumentRecord,
  type EntryId,
  type EntryQuery,
  type EntryRecord,
  type Id,
  type JsonObject,
  type Page,
  type ScanOrder,
  type Seq,
  type Storage,
  type StorageWrite,
  type StoredDocument,
  type SubmissionId,
  type SubmissionQuery,
  type SubmissionRecord,
  type TaskId,
  type TaskQuery,
  type TaskRecord,
} from "@earendil-works/pi-durable";
import { Pool, type PoolConfig } from "pg";

type StoredTask = TaskRecord<JsonValue, JsonValue, JsonValue>;

/** Minimal PostgreSQL client interface satisfied by `pg.PoolClient` and `@electric-sql/pglite`. */
export interface PgClientLike {
  query<R extends Record<string, any> = Record<string, any>>(
    sql: string,
    params?: readonly unknown[],
  ): Promise<{ rows: R[]; rowCount?: number | null }>;
}

/** Minimal PostgreSQL pool/database interface with transaction support. */
export interface PgPoolLike extends PgClientLike {
  transaction<T>(fn: (client: PgClientLike) => Promise<T>): Promise<T>;
  close?(): Promise<void>;
}

export interface PostgresStorageOptions {
  /**
   * Logical partition key isolating sessions inside shared tables
   * (e.g. ModelRelay `account_id`). Default `"default"`.
   */
  readonly namespace?: string;
  /**
   * Prefix for all 8 Postgres tables and their indexes. Must match `^[a-z_][a-z0-9_]*$`.
   * Default `"mr_agent_durable_"`.
   */
  readonly tablePrefix?: string;
  /**
   * Whether `close()` should also close the underlying `PgPoolLike`.
   * Set `false` when many accounts share one `pg.Pool`. Default `false`.
   */
  readonly ownsPool?: boolean;
}

const DEFAULT_TABLE_PREFIX = "mr_agent_durable_";
const DEFAULT_NAMESPACE = "default";
const SAFE_PREFIX_RE = /^[a-z_][a-z0-9_]*$/;

/** Wrap a standard `pg.Pool` into a `PgPoolLike`. */
export function pgPoolAdapter(pool: Pool, options?: { ownsPool?: boolean }): PgPoolLike {
  const owns = options?.ownsPool ?? true;
  if (owns) {
    // pg evicts disconnected idle clients before emitting this event. Without a
    // listener, Node treats this as fatal. Active queries still reject normally.
    pool.on("error", () => {
      console.warn("PostgreSQL pool lost an idle connection");
    });
  }
  return {
    async query<R extends Record<string, any> = Record<string, any>>(
      sql: string,
      params?: readonly unknown[],
    ) {
      const res = await pool.query<R>(sql, params ? [...params] : undefined);
      return { rows: res.rows, rowCount: res.rowCount };
    },
    async transaction<T>(fn: (client: PgClientLike) => Promise<T>): Promise<T> {
      const client = await pool.connect();
      try {
        await client.query("BEGIN");
        const wrapped: PgClientLike = {
          async query<R extends Record<string, any> = Record<string, any>>(
            sql: string,
            params?: readonly unknown[],
          ) {
            const res = await client.query<R>(sql, params ? [...params] : undefined);
            return { rows: res.rows, rowCount: res.rowCount };
          },
        };
        const result = await fn(wrapped);
        await client.query("COMMIT");
        return result;
      } catch (error) {
        try {
          await client.query("ROLLBACK");
        } catch {
          // Preserve the original failure.
        }
        throw error;
      } finally {
        client.release();
      }
    },
    async close(): Promise<void> {
      if (owns) {
        await pool.end();
      }
    },
  };
}

/** Create a `pg.Pool` from a Postgres `DATABASE_URL` and open a `PostgresStorage` on it. */
export async function openPostgresStorage(
  connectionString: string,
  options?: PostgresStorageOptions & { poolConfig?: Omit<PoolConfig, "connectionString"> },
): Promise<PostgresStorage> {
  const pool = new Pool({
    connectionString,
    max: 10,
    idleTimeoutMillis: 30_000,
    connectionTimeoutMillis: 10_000,
    ...options?.poolConfig,
  });
  const adapter = pgPoolAdapter(pool, { ownsPool: true });
  return PostgresStorage.open(adapter, {
    ...options,
    ownsPool: options?.ownsPool ?? true,
  });
}

interface PgTables {
  metadata: string;
  recordIds: string;
  conversations: string;
  entries: string;
  tasks: string;
  submissions: string;
  documents: string;
  documentRevisions: string;
}

function buildTables(prefix: string): PgTables {
  if (!SAFE_PREFIX_RE.test(prefix) || prefix.length > 40) {
    throw new Error(`Invalid Postgres tablePrefix: ${JSON.stringify(prefix)}`);
  }
  return {
    metadata: `${prefix}metadata`,
    recordIds: `${prefix}record_ids`,
    conversations: `${prefix}conversations`,
    entries: `${prefix}entries`,
    tasks: `${prefix}tasks`,
    submissions: `${prefix}submissions`,
    documents: `${prefix}documents`,
    documentRevisions: `${prefix}document_revisions`,
  };
}

function validatePrefix(prefix: string): string {
  if (!SAFE_PREFIX_RE.test(prefix) || prefix.length > 40) {
    throw new Error(`Invalid Postgres tablePrefix: ${JSON.stringify(prefix)}`);
  }
  return prefix;
}

/** Idempotently create all 8 `pi-durable` Postgres tables and indexes (safe under concurrent startup). */
export async function ensurePostgresDurableSchema(
  pool: PgPoolLike,
  tablePrefix: string = DEFAULT_TABLE_PREFIX,
): Promise<void> {
  const p = validatePrefix(tablePrefix);
  const t = buildTables(p);
  await pool.transaction(async (tx) => {
    // Serialize DDL across concurrent replicas/accounts via a deterministic advisory lock key.
    await tx.query("SELECT pg_advisory_xact_lock(hashtext($1))", [`pi_durable_schema:${p}`]);

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.metadata} (
        namespace TEXT PRIMARY KEY,
        next_id BIGINT NOT NULL,
        next_seq BIGINT NOT NULL
      )
    `);

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.recordIds} (
        namespace TEXT NOT NULL,
        id BIGINT NOT NULL,
        record_type TEXT NOT NULL CHECK (record_type IN ('conversation', 'entry', 'task', 'submission', 'document')),
        PRIMARY KEY (namespace, id)
      )
    `);

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.conversations} (
        namespace TEXT NOT NULL,
        id BIGINT NOT NULL,
        owner_conversation_id BIGINT,
        owner_task_id BIGINT,
        record TEXT NOT NULL,
        PRIMARY KEY (namespace, id)
      )
    `);
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}conv_owner_conv_idx ON ${t.conversations} (namespace, owner_conversation_id, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}conv_owner_task_idx ON ${t.conversations} (namespace, owner_task_id, id)`,
    );

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.entries} (
        namespace TEXT NOT NULL,
        id BIGINT NOT NULL,
        conversation_id BIGINT NOT NULL,
        head BIGINT,
        commit_seq BIGINT NOT NULL,
        record TEXT NOT NULL,
        PRIMARY KEY (namespace, id)
      )
    `);
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}entries_conv_idx ON ${t.entries} (namespace, conversation_id, id DESC)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}entries_heads_idx ON ${t.entries} (namespace, conversation_id, id DESC) WHERE head IS NOT NULL`,
    );

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.tasks} (
        namespace TEXT NOT NULL,
        id BIGINT NOT NULL,
        conversation_id BIGINT NOT NULL,
        kind TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'waiting', 'sleeping', 'completing', 'terminal')),
        abort_requested BOOLEAN NOT NULL,
        background BOOLEAN NOT NULL,
        record TEXT NOT NULL,
        PRIMARY KEY (namespace, id)
      )
    `);
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}tasks_status_idx ON ${t.tasks} (namespace, status, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}tasks_conv_idx ON ${t.tasks} (namespace, conversation_id, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}tasks_kind_idx ON ${t.tasks} (namespace, kind, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}tasks_abort_idx ON ${t.tasks} (namespace, abort_requested, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}tasks_bg_idx ON ${t.tasks} (namespace, background, id)`,
    );

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.submissions} (
        namespace TEXT NOT NULL,
        id BIGINT NOT NULL,
        conversation_id BIGINT NOT NULL,
        request_id TEXT,
        status TEXT NOT NULL CHECK (status IN ('queued', 'placed', 'done', 'unanswered')),
        record TEXT NOT NULL,
        PRIMARY KEY (namespace, id)
      )
    `);
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}subs_req_idx ON ${t.submissions} (namespace, conversation_id, request_id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}subs_conv_idx ON ${t.submissions} (namespace, conversation_id, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}subs_status_idx ON ${t.submissions} (namespace, status, id)`,
    );

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.documents} (
        namespace TEXT NOT NULL,
        id BIGINT NOT NULL,
        kind TEXT NOT NULL,
        family BOOLEAN NOT NULL,
        key_value TEXT NOT NULL,
        scope_kind TEXT NOT NULL CHECK (scope_kind IN ('session', 'conversation', 'task')),
        owner_id BIGINT NOT NULL,
        created_at BIGINT NOT NULL,
        retired_at BIGINT,
        record TEXT NOT NULL,
        PRIMARY KEY (namespace, id)
      )
    `);
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}docs_addr_idx ON ${t.documents} (namespace, kind, scope_kind, owner_id, family, key_value, created_at DESC, retired_at)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}docs_scope_idx ON ${t.documents} (namespace, scope_kind, owner_id, id)`,
    );
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}docs_scope_kind_idx ON ${t.documents} (namespace, scope_kind, owner_id, kind, id)`,
    );

    await tx.query(`
      CREATE TABLE IF NOT EXISTS ${t.documentRevisions} (
        namespace TEXT NOT NULL,
        document_id BIGINT NOT NULL,
        seq BIGINT NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('base', 'delta')),
        version INTEGER NOT NULL,
        content TEXT NOT NULL,
        PRIMARY KEY (namespace, document_id, seq)
      )
    `);
    await tx.query(
      `CREATE INDEX IF NOT EXISTS ${p}doc_rev_kind_idx ON ${t.documentRevisions} (namespace, document_id, kind, seq DESC)`,
    );
  });
}

// --- Branded ID & scan helpers ---

function asId<I extends Id<string>>(n: number): I {
  return n as I;
}

function asSeq(n: number): Seq {
  return n as Seq;
}

function scanStart(
  requested: ScanOrder | undefined,
  cursor: Cursor | undefined,
  fallback: ScanOrder,
): { order: ScanOrder; after: number | undefined } {
  if (requested !== undefined && requested !== "ascending" && requested !== "descending") {
    throw new StorageRequestError(`Invalid scan order: ${String(requested)}`);
  }
  if (cursor === undefined) {
    return { order: requested ?? fallback, after: undefined };
  }
  const after = cursor.after;
  const stored = cursor.order;
  if (typeof after !== "number" || !Number.isSafeInteger(after)) {
    throw new StorageRequestError("Invalid storage cursor");
  }
  if (stored !== undefined && stored !== "ascending" && stored !== "descending") {
    throw new StorageRequestError("Invalid storage cursor");
  }
  const order: ScanOrder = stored ?? fallback;
  if (requested !== undefined && requested !== order) {
    throw new StorageRequestError(
      `The cursor continues a ${order} scan; the query asks for ${requested}`,
    );
  }
  return { order, after };
}

function cursorAfterId(cursor: Cursor | undefined): number | undefined {
  if (cursor === undefined) return undefined;
  const after = cursor.after;
  if (after === undefined) return undefined;
  if (typeof after !== "number" || !Number.isSafeInteger(after)) {
    throw new StorageRequestError("Invalid storage cursor");
  }
  return after;
}

function makePage<T extends { readonly id: number }>(
  values: readonly T[],
  limit: number,
  order: ScanOrder = "ascending",
): Page<T, Cursor> {
  const items = values.slice(0, limit);
  if (values.length <= limit) return { items };
  const last = items[items.length - 1];
  if (!last) return { items };
  return { items, next: { after: last.id, order } };
}

function scopeColumns(scope: DocumentRecord["scope"]): { scopeKind: string; ownerId: number } {
  switch (scope.kind) {
    case "session":
      return { scopeKind: "session", ownerId: 0 };
    case "conversation":
      return { scopeKind: "conversation", ownerId: scope.conversationId };
    case "task":
      return { scopeKind: "task", ownerId: scope.taskId };
  }
}

function addressParts(address: DocumentAddress | DocumentCreate | DocumentRecord) {
  const scope = scopeColumns(address.scope);
  return {
    kind: address.kind,
    scopeKind: scope.scopeKind,
    ownerId: scope.ownerId,
    family: address.key !== undefined,
    keyValue: address.key ?? "",
  };
}

function addressColumnsKey(
  kind: string,
  scopeKind: string,
  ownerId: number,
  family: boolean,
  keyValue: string,
): string {
  return JSON.stringify([kind, scopeKind, ownerId, family ? 1 : 0, keyValue]);
}

function addressKey(address: DocumentAddress | DocumentCreate | DocumentRecord): string {
  const p = addressParts(address);
  return addressColumnsKey(p.kind, p.scopeKind, p.ownerId, p.family, p.keyValue);
}

function isCurrentOnly(record: DocumentRecord): boolean {
  return record.scope.kind !== "conversation" || record.history === "latest";
}

function isAliveAt(record: DocumentRecord, at: DocumentPoint): boolean {
  if (at === "current") return record.retiredAt === undefined;
  return record.createdAt <= at && (record.retiredAt === undefined || at < record.retiredAt);
}

function claimOf(write: StorageWrite): { id: number; table: string } | undefined {
  switch (write.type) {
    case "conversation":
    case "entry":
    case "task":
    case "submission":
      return { id: write.value.id, table: write.type };
    case "document.create":
    case "document.copy":
      return { id: write.record.id, table: "document" };
    case "document.change":
    case "document.retire":
      return undefined;
  }
}

interface DocumentAction {
  create?: DocumentCreate;
  copy?: DocumentCopySource;
  content?: DocumentContent;
  retire: boolean;
}

function prepareDocumentActions(writes: readonly StorageWrite[]): Map<number, DocumentAction> {
  const actions = new Map<number, DocumentAction>();
  for (const write of writes) {
    if (
      write.type !== "document.create" &&
      write.type !== "document.copy" &&
      write.type !== "document.change" &&
      write.type !== "document.retire"
    ) {
      continue;
    }
    const id =
      write.type === "document.create" || write.type === "document.copy"
        ? write.record.id
        : write.id;
    let action = actions.get(id);
    if (action === undefined) {
      action = { retire: false };
      actions.set(id, action);
    }
    switch (write.type) {
      case "document.create":
        if (action.create !== undefined || action.content !== undefined || action.copy !== undefined) {
          throw new Error(`Document ${id} has more than one content command`);
        }
        action.create = write.record;
        action.content = write.content;
        break;
      case "document.copy":
        if (action.create !== undefined || action.content !== undefined || action.copy !== undefined) {
          throw new Error(`Document ${id} has more than one content command`);
        }
        action.create = write.record;
        action.copy = write.source;
        break;
      case "document.change":
        if (action.content !== undefined || action.copy !== undefined) {
          throw new Error(`Document ${id} has more than one content command`);
        }
        action.content = write.content;
        break;
      case "document.retire":
        if (action.retire) {
          throw new Error(`Document ${id} is retired more than once`);
        }
        action.retire = true;
        break;
    }
  }
  return actions;
}

class PgCommitState {
  private readonly recordIds: Map<number, string>;
  private readonly documents: Map<number, DocumentRecord>;
  private readonly versions: Map<number, number>;
  private readonly current: Map<string, number | undefined>;

  private constructor(
    recordIds: Map<number, string>,
    documents: Map<number, DocumentRecord>,
    versions: Map<number, number>,
    current: Map<string, number | undefined>,
  ) {
    this.recordIds = recordIds;
    this.documents = documents;
    this.versions = versions;
    this.current = current;
  }

  static async read(
    tx: PgClientLike,
    tables: PgTables,
    namespace: string,
    batches: readonly (readonly StorageWrite[])[],
  ): Promise<PgCommitState> {
    const ids = new Set<number>();
    const docIds = new Set<number>();
    const deltaIds = new Set<number>();
    const addresses = new Map<string, ReturnType<typeof addressParts>>();

    for (const writes of batches) {
      for (const write of writes) {
        const claim = claimOf(write);
        if (claim !== undefined) ids.add(claim.id);
        switch (write.type) {
          case "document.create":
          case "document.copy":
            docIds.add(write.record.id);
            addresses.set(addressKey(write.record), addressParts(write.record));
            break;
          case "document.change":
            docIds.add(write.id);
            if (write.content.kind === "delta") deltaIds.add(write.id);
            break;
          case "document.retire":
            docIds.add(write.id);
            break;
          default:
            break;
        }
      }
    }

    const recordIds = new Map<number, string>();
    if (ids.size > 0) {
      const res = await tx.query<{ id: string | number; record_type: string }>(
        `SELECT id, record_type FROM ${tables.recordIds} WHERE namespace = $1 AND id = ANY($2::bigint[])`,
        [namespace, [...ids]],
      );
      for (const row of res.rows) {
        recordIds.set(Number(row.id), row.record_type);
      }
    }

    const documents = new Map<number, DocumentRecord>();
    if (docIds.size > 0) {
      const res = await tx.query<{ record: string }>(
        `SELECT record FROM ${tables.documents} WHERE namespace = $1 AND id = ANY($2::bigint[])`,
        [namespace, [...docIds]],
      );
      for (const row of res.rows) {
        const record = JSON.parse(row.record) as DocumentRecord;
        documents.set(record.id, record);
      }
    }

    const versions = new Map<number, number>();
    if (deltaIds.size > 0) {
      const res = await tx.query<{ document_id: string | number; version: number }>(
        `SELECT DISTINCT ON (document_id) document_id, version
         FROM ${tables.documentRevisions}
         WHERE namespace = $1 AND document_id = ANY($2::bigint[])
         ORDER BY document_id, seq DESC`,
        [namespace, [...deltaIds]],
      );
      for (const row of res.rows) {
        versions.set(Number(row.document_id), Number(row.version));
      }
    }

    const current = new Map<string, number | undefined>();
    for (const key of addresses.keys()) current.set(key, undefined);
    if (addresses.size > 0) {
      const addrList = [...addresses.values()];
      const kinds = addrList.map((a) => a.kind);
      const scopeKinds = addrList.map((a) => a.scopeKind);
      const ownerIds = addrList.map((a) => a.ownerId);
      const families = addrList.map((a) => a.family);
      const keyValues = addrList.map((a) => a.keyValue);
      const res = await tx.query<{
        id: string | number;
        kind: string;
        scope_kind: string;
        owner_id: string | number;
        family: boolean;
        key_value: string;
      }>(
        `SELECT d.id, d.kind, d.scope_kind, d.owner_id, d.family, d.key_value
         FROM unnest($2::text[], $3::text[], $4::bigint[], $5::boolean[], $6::text[])
              AS a(kind, scope_kind, owner_id, family, key_value)
         JOIN ${tables.documents} AS d
           ON d.namespace = $1
          AND d.kind = a.kind
          AND d.scope_kind = a.scope_kind
          AND d.owner_id = a.owner_id
          AND d.family = a.family
          AND d.key_value = a.key_value
         WHERE d.retired_at IS NULL`,
        [namespace, kinds, scopeKinds, ownerIds, families, keyValues],
      );
      for (const row of res.rows) {
        current.set(
          addressColumnsKey(
            row.kind,
            row.scope_kind,
            Number(row.owner_id),
            Boolean(row.family),
            row.key_value,
          ),
          Number(row.id),
        );
      }
    }

    return new PgCommitState(recordIds, documents, versions, current);
  }

  check(writes: readonly StorageWrite[], actions: Map<number, DocumentAction>): void {
    this.checkIds(writes);
    this.checkDocuments(actions);
  }

  apply(writes: readonly StorageWrite[], actions: Map<number, DocumentAction>, seq: Seq): void {
    for (const write of writes) {
      const claim = claimOf(write);
      if (claim !== undefined) this.recordIds.set(claim.id, claim.table);
    }
    for (const [id, action] of actions) {
      if (action.create !== undefined) {
        const record: DocumentRecord = {
          ...action.create,
          createdAt: seq,
          ...(action.retire ? { retiredAt: seq } : {}),
        };
        this.documents.set(id, record);
        if (!action.retire) {
          this.current.set(addressKey(record), id);
        }
      } else if (action.retire) {
        const prev = this.documents.get(id)!;
        const record: DocumentRecord = { ...prev, retiredAt: seq };
        this.documents.set(id, record);
        const key = addressKey(record);
        if (this.current.get(key) === id) {
          this.current.set(key, undefined);
        }
      }
      if (action.content !== undefined) {
        this.versions.set(id, action.content.version);
      }
    }
  }

  document(id: number): DocumentRecord {
    return this.documents.get(id)!;
  }

  private checkIds(writes: readonly StorageWrite[]): void {
    const claimed = new Map<number, string>();
    for (const write of writes) {
      const claim = claimOf(write);
      if (claim === undefined) continue;
      const { id, table } = claim;
      const existing = this.recordIds.get(id);
      const earlier = claimed.get(id);
      if (table === "conversation" || table === "entry" || table === "document") {
        if (existing !== undefined) {
          throw new Error(`ID ${id} already belongs to ${existing}`);
        }
        if (earlier !== undefined) {
          throw new Error(`ID ${id} is written more than once`);
        }
      } else {
        if (existing !== undefined && existing !== table) {
          throw new Error(`ID ${id} already belongs to ${existing}`);
        }
        if (earlier !== undefined && earlier !== table) {
          throw new Error(`ID ${id} is written as two record types`);
        }
      }
      claimed.set(id, table);
    }
  }

  private checkDocuments(actions: Map<number, DocumentAction>): void {
    const liveCounts = new Map<string, number>();
    for (const [id, action] of actions) {
      if (action.copy !== undefined && actions.has(action.copy.id)) {
        throw new Error(`Document copy ${id} source is changed in the copy batch`);
      }
      const existing = this.documents.get(id);
      if (action.create === undefined && existing === undefined) {
        throw new Error(`Unknown document: ${id}`);
      }
      if (action.create !== undefined && existing !== undefined) {
        throw new Error(`Document ${id} already exists`);
      }
      if (existing?.retiredAt !== undefined) {
        throw new Error(`Document ${id} is retired`);
      }
      if (action.content?.kind === "delta") {
        const previous = this.versions.get(id);
        if (previous === undefined) {
          throw new Error(`Document ${id} delta has no base`);
        }
        if (previous !== action.content.version) {
          throw new Error(`Document ${id} version transition requires a base`);
        }
      }
      if (action.create === undefined && !action.retire) continue;
      const key = addressKey(action.create ?? existing!);
      let live = liveCounts.get(key);
      if (live === undefined) {
        live = this.current.get(key) === undefined ? 0 : 1;
      }
      if (action.retire && existing !== undefined) live--;
      if (action.create !== undefined && !action.retire) live++;
      liveCounts.set(key, live);
    }
    for (const live of liveCounts.values()) {
      if (live > 1) {
        throw new Error("Document address already has a current incarnation");
      }
    }
  }
}

async function batchInsert(
  tx: PgClientLike,
  table: string,
  columns: readonly string[],
  rows: readonly (readonly unknown[])[],
  conflictSql = "",
): Promise<void> {
  if (rows.length === 0) return;
  const colsPerRow = columns.length;
  // Postgres parameter limit is 65535; chunk comfortably below that.
  const maxRowsPerStmt = Math.max(1, Math.floor(20_000 / colsPerRow));
  const colList = columns.join(", ");
  for (let offset = 0; offset < rows.length; offset += maxRowsPerStmt) {
    const chunk = rows.slice(offset, offset + maxRowsPerStmt);
    const params: unknown[] = [];
    const tuples: string[] = [];
    for (const row of chunk) {
      const placeholders: string[] = [];
      for (const value of row) {
        params.push(value);
        placeholders.push(`$${params.length}`);
      }
      tuples.push(`(${placeholders.join(", ")})`);
    }
    const suffix = conflictSql ? ` ${conflictSql}` : "";
    await tx.query(`INSERT INTO ${table} (${colList}) VALUES ${tuples.join(", ")}${suffix}`, params);
  }
}

class PgPendingWrites {
  private readonly recordIds = new Map<number, string>();
  private readonly conversations: unknown[][] = [];
  private readonly entries: unknown[][] = [];
  private readonly tasks = new Map<number, unknown[]>();
  private readonly submissions = new Map<number, unknown[]>();
  private readonly documents = new Map<number, DocumentRecord>();
  private readonly cleared = new Set<number>();
  private readonly revisions = new Map<number, unknown[][]>();

  add(
    namespace: string,
    writes: readonly StorageWrite[],
    actions: Map<number, DocumentAction>,
    seq: Seq,
    state: PgCommitState,
  ): void {
    for (const write of writes) {
      this.addWrite(namespace, write, seq);
    }
    for (const [id, action] of actions) {
      this.addDocument(namespace, id, action, seq, state.document(id));
    }
  }

  private addWrite(namespace: string, write: StorageWrite, seq: Seq): void {
    const claim = claimOf(write);
    if (claim !== undefined) {
      this.recordIds.set(claim.id, claim.table);
    }
    switch (write.type) {
      case "conversation":
        this.conversations.push([
          namespace,
          write.value.id,
          write.value.owner?.conversationId ?? null,
          write.value.owner?.taskId ?? null,
          JSON.stringify(write.value),
        ]);
        break;
      case "entry":
        this.entries.push([
          namespace,
          write.value.id,
          write.value.conversationId,
          write.value.head ?? null,
          seq,
          JSON.stringify(write.value),
        ]);
        break;
      case "task":
        this.tasks.set(write.value.id, [
          namespace,
          write.value.id,
          write.value.conversationId,
          write.value.kind,
          write.value.state.status,
          Boolean(write.value.abortRequested),
          Boolean(write.value.background),
          JSON.stringify(write.value),
        ]);
        break;
      case "submission":
        this.submissions.set(write.value.id, [
          namespace,
          write.value.id,
          write.value.conversationId,
          write.value.requestId ?? null,
          write.value.status,
          JSON.stringify(write.value),
        ]);
        break;
      default:
        break;
    }
  }

  private addDocument(
    namespace: string,
    id: number,
    action: DocumentAction,
    seq: Seq,
    record: DocumentRecord,
  ): void {
    if (action.create !== undefined || action.retire) {
      this.documents.set(id, record);
    }
    const content = action.content;
    if (content !== undefined) {
      if (content.kind === "base" && isCurrentOnly(record)) {
        this.clear(id);
      }
      const encoded =
        content.kind === "base" ? JSON.stringify(content.value) : JSON.stringify(content.ops);
      let list = this.revisions.get(id);
      if (list === undefined) {
        list = [];
        this.revisions.set(id, list);
      }
      list.push([namespace, id, seq, content.kind, content.version, encoded]);
    }
    if (action.retire && isCurrentOnly(record)) {
      this.clear(id);
    }
  }

  private clear(id: number): void {
    this.cleared.add(id);
    this.revisions.delete(id);
  }

  async flush(tx: PgClientLike, tables: PgTables, namespace: string): Promise<void> {
    await batchInsert(
      tx,
      tables.recordIds,
      ["namespace", "id", "record_type"],
      [...this.recordIds].map(([id, table]) => [namespace, id, table]),
      "ON CONFLICT (namespace, id) DO NOTHING",
    );
    await batchInsert(
      tx,
      tables.conversations,
      ["namespace", "id", "owner_conversation_id", "owner_task_id", "record"],
      this.conversations,
    );
    await batchInsert(
      tx,
      tables.entries,
      ["namespace", "id", "conversation_id", "head", "commit_seq", "record"],
      this.entries,
    );
    await batchInsert(
      tx,
      tables.tasks,
      ["namespace", "id", "conversation_id", "kind", "status", "abort_requested", "background", "record"],
      [...this.tasks.values()],
      `ON CONFLICT (namespace, id) DO UPDATE SET
        conversation_id = EXCLUDED.conversation_id,
        kind = EXCLUDED.kind,
        status = EXCLUDED.status,
        abort_requested = EXCLUDED.abort_requested,
        background = EXCLUDED.background,
        record = EXCLUDED.record`,
    );
    await batchInsert(
      tx,
      tables.submissions,
      ["namespace", "id", "conversation_id", "request_id", "status", "record"],
      [...this.submissions.values()],
      `ON CONFLICT (namespace, id) DO UPDATE SET
        conversation_id = EXCLUDED.conversation_id,
        request_id = EXCLUDED.request_id,
        status = EXCLUDED.status,
        record = EXCLUDED.record`,
    );
    await batchInsert(
      tx,
      tables.documents,
      [
        "namespace",
        "id",
        "kind",
        "family",
        "key_value",
        "scope_kind",
        "owner_id",
        "created_at",
        "retired_at",
        "record",
      ],
      [...this.documents.values()].map((record) => {
        const parts = addressParts(record);
        return [
          namespace,
          record.id,
          parts.kind,
          parts.family,
          parts.keyValue,
          parts.scopeKind,
          parts.ownerId,
          record.createdAt,
          record.retiredAt ?? null,
          JSON.stringify(record),
        ];
      }),
      `ON CONFLICT (namespace, id) DO UPDATE SET
        retired_at = EXCLUDED.retired_at,
        record = EXCLUDED.record`,
    );
    if (this.cleared.size > 0) {
      await tx.query(
        `DELETE FROM ${tables.documentRevisions} WHERE namespace = $1 AND document_id = ANY($2::bigint[])`,
        [namespace, [...this.cleared]],
      );
    }
    await batchInsert(
      tx,
      tables.documentRevisions,
      ["namespace", "document_id", "seq", "kind", "version", "content"],
      [...this.revisions.values()].flat(),
    );

    this.recordIds.clear();
    this.conversations.length = 0;
    this.entries.length = 0;
    this.tasks.clear();
    this.submissions.clear();
    this.documents.clear();
    this.cleared.clear();
    this.revisions.clear();
  }
}

/** Native PostgreSQL implementation of `@earendil-works/pi-durable`'s `Storage` interface. */
export class PostgresStorage implements Storage {
  readonly namespace: string;
  private readonly pool: PgPoolLike;
  private readonly tables: PgTables;
  private readonly ownsPool: boolean;
  private nextId: number;
  private closed = false;
  private closing: Promise<void> | undefined;
  private admittedReads = 0;
  private readsDrained: (() => void) | undefined;
  private commitQueue: Promise<unknown> = Promise.resolve();

  private rootLedger?: {
    conversationId: ConversationId;
    latestEntryId: number;
    latestCompactionId: number;
    compactionCount: number;
  };

  private constructor(
    pool: PgPoolLike,
    tables: PgTables,
    namespace: string,
    nextId: number,
    ownsPool: boolean,
  ) {
    this.pool = pool;
    this.tables = tables;
    this.namespace = namespace;
    this.nextId = nextId;
    this.ownsPool = ownsPool;
  }

  /** Ensure schema + namespace metadata exist and open a `PostgresStorage`. */
  static async open(pool: PgPoolLike, options: PostgresStorageOptions = {}): Promise<PostgresStorage> {
    const tablePrefix = options.tablePrefix ?? DEFAULT_TABLE_PREFIX;
    const namespace = options.namespace ?? DEFAULT_NAMESPACE;
    const ownsPool = options.ownsPool ?? false;
    const tables = buildTables(tablePrefix);

    try {
      await ensurePostgresDurableSchema(pool, tablePrefix);
      const nextId = await pool.transaction(async (tx) => {
        await tx.query(
          `INSERT INTO ${tables.metadata} (namespace, next_id, next_seq)
           VALUES ($1, 2, 1)
           ON CONFLICT (namespace) DO NOTHING`,
          [namespace],
        );
        const res = await tx.query<{ next_id: string | number }>(
          `SELECT next_id FROM ${tables.metadata} WHERE namespace = $1`,
          [namespace],
        );
        const row = res.rows[0];
        if (!row) {
          throw new Error(`Durable Postgres metadata is missing for namespace ${namespace}`);
        }
        return Number(row.next_id);
      });
      return new PostgresStorage(pool, tables, namespace, nextId, ownsPool);
    } catch (error) {
      if (ownsPool && pool.close) {
        try {
          await pool.close();
        } catch {
          // Preserve initialization error.
        }
      }
      throw error;
    }
  }

  commit(
    batches: readonly (readonly StorageWrite[])[],
    receive: (index: number, seq: Seq) => void,
    _context: Context,
  ): Promise<CommitResult> {
    this.assertOpen();
    const run = this.commitQueue.then(() => this.commitSerialized(batches, receive));
    this.commitQueue = run.catch(() => {});
    return run;
  }

  private async commitSerialized(
    batches: readonly (readonly StorageWrite[])[],
    receive: (index: number, seq: Seq) => void,
  ): Promise<CommitResult> {
    this.assertOpen();
    const seqs: Seq[] = [];
    let refused: { error: unknown } | undefined;
    let candidateNextId = this.nextId;

    await this.pool.transaction(async (tx) => {
      const metaRes = await tx.query<{ next_id: string | number; next_seq: string | number }>(
        `SELECT next_id, next_seq FROM ${this.tables.metadata} WHERE namespace = $1 FOR UPDATE`,
        [this.namespace],
      );
      const metadata = metaRes.rows[0];
      if (!metadata) {
        throw new Error(`Durable Postgres metadata is missing for namespace ${this.namespace}`);
      }
      let nextSeq = Number(metadata.next_seq);
      const storedNextId = Number(metadata.next_id);

      const state = await PgCommitState.read(tx, this.tables, this.namespace, batches);
      const pending = new PgPendingWrites();

      for (const writes of batches) {
        const checked = await this.checkBatch(tx, state, pending, writes);
        if (checked.kind === "refused") {
          refused = { error: checked.refused };
          break;
        }
        const seq = asSeq(nextSeq++);
        state.apply(writes, checked.actions, seq);
        pending.add(this.namespace, writes, checked.actions, seq, state);
        seqs.push(seq);
        candidateNextId = Math.max(candidateNextId, this.candidateNextId(writes));
      }

      await pending.flush(tx, this.tables, this.namespace);
      if (seqs.length > 0) {
        await tx.query(
          `UPDATE ${this.tables.metadata} SET next_id = $2, next_seq = $3 WHERE namespace = $1`,
          [this.namespace, Math.max(storedNextId, candidateNextId), nextSeq],
        );
      }
    });

    this.nextId = Math.max(this.nextId, candidateNextId);
    for (const [index, seq] of seqs.entries()) {
      receive(index, seq);
    }
    return refused === undefined
      ? { kind: "stored", stored: seqs.length }
      : { kind: "refused", stored: seqs.length, refused: refused.error };
  }

  private async checkBatch(
    tx: PgClientLike,
    state: PgCommitState,
    pending: PgPendingWrites,
    writes: readonly StorageWrite[],
  ): Promise<
    | { kind: "checked"; actions: Map<number, DocumentAction> }
    | { kind: "refused"; refused: unknown }
  > {
    let actions: Map<number, DocumentAction>;
    try {
      actions = prepareDocumentActions(writes);
      state.check(writes, actions);
    } catch (error) {
      return { kind: "refused", refused: error };
    }

    if (![...actions.values()].some((action) => action.copy !== undefined)) {
      return { kind: "checked", actions };
    }

    await pending.flush(tx, this.tables, this.namespace);
    let dbFailed = false;
    const watchedTx: PgClientLike = {
      async query(sql, params) {
        try {
          return await tx.query(sql, params);
        } catch (error) {
          dbFailed = true;
          throw error;
        }
      },
    };
    try {
      await this.resolveCopies(watchedTx, actions);
    } catch (error) {
      if (dbFailed) throw error;
      return { kind: "refused", refused: error };
    }
    return { kind: "checked", actions };
  }

  async mintId<I extends Id<string>>(): Promise<I> {
    this.assertOpen();
    if (!Number.isSafeInteger(this.nextId)) {
      throw new Error("ID space is exhausted");
    }
    return asId<I>(this.nextId++);
  }

  async conversation(id: ConversationId, _context: Context): Promise<ConversationRecord | undefined> {
    this.assertOpen();
    return this.readConversation(id);
  }

  async scanConversations(
    query: ConversationQuery,
    limit: number,
    cursor: Cursor | undefined,
    _context: Context,
  ): Promise<Page<ConversationRecord, Cursor>> {
    this.assertOpen();
    const start = scanStart(query.order, cursor, "ascending");
    const params: unknown[] = [this.namespace];
    const clauses: string[] = ["namespace = $1"];
    if (start.order === "ascending") {
      params.push(start.after ?? -1);
      clauses.push(`id > $${params.length}`);
    } else {
      params.push(start.after ?? Number.MAX_SAFE_INTEGER);
      clauses.push(`id < $${params.length}`);
    }
    if (query.ownerConversationId !== undefined) {
      params.push(query.ownerConversationId);
      clauses.push(`owner_conversation_id = $${params.length}`);
    }
    if (query.ownerTaskId !== undefined) {
      params.push(query.ownerTaskId);
      clauses.push(`owner_task_id = $${params.length}`);
    }
    params.push(limit + 1);
    const dir = start.order === "ascending" ? "ASC" : "DESC";
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.conversations}
       WHERE ${clauses.join(" AND ")}
       ORDER BY id ${dir}
       LIMIT $${params.length}`,
      params,
    );
    return makePage(
      res.rows.map((r) => JSON.parse(r.record) as ConversationRecord),
      limit,
      start.order,
    );
  }

  entry(
    id: EntryId,
    context: Context,
  ): Promise<{ readonly entry: EntryRecord; readonly commitSeq: Seq } | undefined>;
  entry(
    conversationId: ConversationId,
    id: EntryId,
    context: Context,
  ): Promise<{ readonly entry: EntryRecord; readonly commitSeq: Seq } | undefined>;
  entry(
    idOrConversationId: EntryId | ConversationId,
    idOrContext: EntryId | Context,
    context?: Context,
  ): Promise<{ readonly entry: EntryRecord; readonly commitSeq: Seq } | undefined> {
    return this.admitRead(() => this.readEntry(idOrConversationId, idOrContext, context));
  }

  /**
   * The root conversation has no inherited entries. Read its tail and count
   * only compaction heads in the same snapshot. After the first read, the
   * append-only entry IDs let us skip everything already counted.
   */
  inspectRootLedger(conversationId: ConversationId) {
    return this.admitRead(async () => {
      const previous = this.rootLedger?.conversationId === conversationId ? this.rootLedger : undefined;
      const { rows } = await this.pool.query<{
        tail: string | null;
        latest: string | null;
        added: string;
      }>(
        `SELECT (SELECT max(id) FROM ${this.tables.entries}
                 WHERE namespace = $1 AND conversation_id = $2) AS tail,
                max(id) AS latest, count(*) AS added
         FROM ${this.tables.entries}
         WHERE namespace = $1 AND conversation_id = $2 AND head IS NOT NULL
           AND id > $3 AND record::json->>'kind' = $4`,
        [this.namespace, conversationId, previous?.latestEntryId ?? 0, CompactionEntry.kind],
      );
      const row = rows[0]!;
      const ledger = {
        latestEntryId: Number(row.tail ?? 0),
        latestCompactionId: Number(row.latest ?? previous?.latestCompactionId ?? 0),
        compactionCount: (previous?.compactionCount ?? 0) + Number(row.added),
      };
      // Concurrent reports can finish out of order.
      if (!this.rootLedger || ledger.latestEntryId >= this.rootLedger.latestEntryId) {
        this.rootLedger = { conversationId, ...ledger };
      }
      return ledger;
    });
  }

  findLatestHeadMarker(
    conversationId: ConversationId,
    atOrBeforeEntryId: EntryId | undefined,
    _context: Context,
  ): Promise<(EntryRecord & { readonly head: EntryId }) | undefined> {
    return this.admitRead(() => this.readLatestHeadMarker(conversationId, atOrBeforeEntryId));
  }

  scanEntries(
    query: EntryQuery,
    limit: number,
    cursor: Cursor | undefined,
    _context: Context,
  ): Promise<Page<EntryRecord, Cursor>> {
    return this.admitRead(() => this.readEntries(query, limit, cursor));
  }

  private async readEntry(
    idOrConversationId: EntryId | ConversationId,
    idOrContext: EntryId | Context,
    context?: Context,
  ): Promise<{ readonly entry: EntryRecord; readonly commitSeq: Seq } | undefined> {
    const id =
      context === undefined
        ? (idOrConversationId as EntryId)
        : typeof idOrContext === "number"
          ? (idOrContext as EntryId)
          : undefined;
    if (id === undefined) {
      throw new StorageRequestError("Storage.entry() requires an entry ID");
    }

    let conversation: ConversationRecord | undefined;
    if (context !== undefined) {
      const conversationId = idOrConversationId as ConversationId;
      conversation = await this.readConversation(conversationId);
      if (conversation === undefined) {
        throw new StorageRequestError(`Unknown conversation: ${conversationId}`);
      }
    }

    const res = await this.pool.query<{ record: string; commit_seq: string | number }>(
      `SELECT record, commit_seq FROM ${this.tables.entries} WHERE namespace = $1 AND id = $2`,
      [this.namespace, id],
    );
    const row = res.rows[0];
    if (!row) return undefined;

    const entry = JSON.parse(row.record) as EntryRecord;
    if (conversation !== undefined) {
      let upperEntryId = Number.POSITIVE_INFINITY;
      while (conversation.id !== entry.conversationId) {
        if (conversation.parent === undefined) return undefined;
        upperEntryId = Math.min(upperEntryId, conversation.parent.at);
        conversation = await this.readConversation(conversation.parent.conversationId);
        if (conversation === undefined) return undefined;
      }
      if (entry.id > upperEntryId) return undefined;
    }

    return { entry, commitSeq: asSeq(Number(row.commit_seq)) };
  }

  private async readLatestHeadMarker(
    conversationId: ConversationId,
    atOrBeforeEntryId: EntryId | undefined,
  ): Promise<(EntryRecord & { readonly head: EntryId }) | undefined> {
    let conversation = await this.readConversation(conversationId);
    if (conversation === undefined) {
      throw new StorageRequestError(`Unknown conversation: ${conversationId}`);
    }
    let upper: number | undefined = atOrBeforeEntryId;
    while (true) {
      const res =
        upper === undefined
          ? await this.pool.query<{ record: string }>(
              `SELECT record FROM ${this.tables.entries}
               WHERE namespace = $1 AND conversation_id = $2 AND head IS NOT NULL
               ORDER BY id DESC LIMIT 1`,
              [this.namespace, conversation.id],
            )
          : await this.pool.query<{ record: string }>(
              `SELECT record FROM ${this.tables.entries}
               WHERE namespace = $1 AND conversation_id = $2 AND head IS NOT NULL AND id <= $3
               ORDER BY id DESC LIMIT 1`,
              [this.namespace, conversation.id, upper],
            );
      const row = res.rows[0];
      if (row) {
        return JSON.parse(row.record) as EntryRecord & { readonly head: EntryId };
      }
      if (conversation.parent === undefined) return undefined;
      upper = upper === undefined ? conversation.parent.at : Math.min(upper, conversation.parent.at);
      conversation = await this.readConversation(conversation.parent.conversationId);
      if (conversation === undefined) return undefined;
    }
  }

  private async readEntries(
    query: EntryQuery,
    limit: number,
    cursor: Cursor | undefined,
  ): Promise<Page<EntryRecord, Cursor>> {
    const { order, after } = scanStart(query.order, cursor, "descending");
    if (order === "ascending") {
      return this.readEntriesAscending(query, limit, after);
    }

    let conversation = await this.readConversation(query.conversationId);
    if (conversation === undefined) {
      throw new StorageRequestError(`Unknown conversation: ${query.conversationId}`);
    }
    let upper: number | undefined = query.maxEntryId;
    if (after !== undefined) {
      upper = Math.min(upper ?? Number.MAX_SAFE_INTEGER, after - 1);
    }
    const values: EntryRecord[] = [];
    while (true) {
      const params: unknown[] = [this.namespace, conversation.id];
      const clauses = ["namespace = $1", "conversation_id = $2"];
      if (query.minEntryId !== undefined) {
        params.push(query.minEntryId);
        clauses.push(`id >= $${params.length}`);
      }
      if (upper !== undefined) {
        params.push(upper);
        clauses.push(`id <= $${params.length}`);
      }
      params.push(limit + 1 - values.length);
      const res = await this.pool.query<{ record: string }>(
        `SELECT record FROM ${this.tables.entries}
         WHERE ${clauses.join(" AND ")}
         ORDER BY id DESC
         LIMIT $${params.length}`,
        params,
      );
      for (const row of res.rows) {
        values.push(JSON.parse(row.record) as EntryRecord);
      }
      if (values.length > limit || conversation.parent === undefined) break;
      upper = upper === undefined ? conversation.parent.at : Math.min(upper, conversation.parent.at);
      if (query.minEntryId !== undefined && upper < query.minEntryId) break;
      conversation = await this.readConversation(conversation.parent.conversationId);
      if (conversation === undefined) break;
    }
    return makePage(values, limit, "descending");
  }

  private async readEntriesAscending(
    query: EntryQuery,
    limit: number,
    after: number | undefined,
  ): Promise<Page<EntryRecord, Cursor>> {
    const segments: Array<{ conversationId: ConversationId; upper: number | undefined }> = [];
    let conversation = await this.readConversation(query.conversationId);
    if (conversation === undefined) {
      throw new StorageRequestError(`Unknown conversation: ${query.conversationId}`);
    }
    let upper: number | undefined = query.maxEntryId;
    while (true) {
      segments.push({ conversationId: conversation.id, upper });
      if (conversation.parent === undefined) break;
      upper = upper === undefined ? conversation.parent.at : Math.min(upper, conversation.parent.at);
      if (query.minEntryId !== undefined && upper < query.minEntryId) break;
      conversation = await this.readConversation(conversation.parent.conversationId);
      if (conversation === undefined) break;
    }

    let lower: number | undefined = query.minEntryId;
    if (after !== undefined) {
      lower = Math.max(lower ?? after + 1, after + 1);
    }

    const values: EntryRecord[] = [];
    for (const segment of segments.reverse()) {
      const params: unknown[] = [this.namespace, segment.conversationId];
      const clauses = ["namespace = $1", "conversation_id = $2"];
      if (lower !== undefined) {
        params.push(lower);
        clauses.push(`id >= $${params.length}`);
      }
      if (segment.upper !== undefined) {
        params.push(segment.upper);
        clauses.push(`id <= $${params.length}`);
      }
      params.push(limit + 1 - values.length);
      const res = await this.pool.query<{ record: string }>(
        `SELECT record FROM ${this.tables.entries}
         WHERE ${clauses.join(" AND ")}
         ORDER BY id ASC
         LIMIT $${params.length}`,
        params,
      );
      for (const row of res.rows) {
        values.push(JSON.parse(row.record) as EntryRecord);
      }
      if (values.length > limit) break;
    }
    return makePage(values, limit, "ascending");
  }

  async task(id: TaskId, _context: Context): Promise<StoredTask | undefined> {
    this.assertOpen();
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.tasks} WHERE namespace = $1 AND id = $2`,
      [this.namespace, id],
    );
    const row = res.rows[0];
    return row ? (JSON.parse(row.record) as StoredTask) : undefined;
  }

  async scanTasks(
    query: TaskQuery,
    limit: number,
    cursor: Cursor | undefined,
    _context: Context,
  ): Promise<Page<StoredTask, Cursor>> {
    this.assertOpen();
    const start = scanStart(query.order, cursor, "ascending");
    const params: unknown[] = [this.namespace];
    const clauses: string[] = ["namespace = $1"];
    if (start.order === "ascending") {
      params.push(start.after ?? -1);
      clauses.push(`id > $${params.length}`);
    } else {
      params.push(start.after ?? Number.MAX_SAFE_INTEGER);
      clauses.push(`id < $${params.length}`);
    }
    if (query.conversationId !== undefined) {
      params.push(query.conversationId);
      clauses.push(`conversation_id = $${params.length}`);
    }
    if (query.kind !== undefined) {
      params.push(query.kind);
      clauses.push(`kind = $${params.length}`);
    }
    if (query.status !== undefined) {
      params.push(query.status);
      clauses.push(`status = $${params.length}`);
    }
    if (query.abortRequested !== undefined) {
      params.push(Boolean(query.abortRequested));
      clauses.push(`abort_requested = $${params.length}`);
    }
    if (query.background !== undefined) {
      params.push(Boolean(query.background));
      clauses.push(`background = $${params.length}`);
    }
    params.push(limit + 1);
    const dir = start.order === "ascending" ? "ASC" : "DESC";
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.tasks}
       WHERE ${clauses.join(" AND ")}
       ORDER BY id ${dir}
       LIMIT $${params.length}`,
      params,
    );
    return makePage(
      res.rows.map((r) => JSON.parse(r.record) as StoredTask),
      limit,
      start.order,
    );
  }

  async submission(id: SubmissionId, _context: Context): Promise<SubmissionRecord | undefined> {
    this.assertOpen();
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.submissions} WHERE namespace = $1 AND id = $2`,
      [this.namespace, id],
    );
    const row = res.rows[0];
    return row ? (JSON.parse(row.record) as SubmissionRecord) : undefined;
  }

  async scanSubmissions(
    query: SubmissionQuery,
    limit: number,
    cursor: Cursor | undefined,
    _context: Context,
  ): Promise<Page<SubmissionRecord, Cursor>> {
    this.assertOpen();
    const start = scanStart(query.order, cursor, "ascending");
    const params: unknown[] = [this.namespace];
    const clauses: string[] = ["namespace = $1"];
    if (start.order === "ascending") {
      params.push(start.after ?? -1);
      clauses.push(`id > $${params.length}`);
    } else {
      params.push(start.after ?? Number.MAX_SAFE_INTEGER);
      clauses.push(`id < $${params.length}`);
    }
    if (query.conversationId !== undefined) {
      params.push(query.conversationId);
      clauses.push(`conversation_id = $${params.length}`);
    }
    if (query.status !== undefined) {
      params.push(query.status);
      clauses.push(`status = $${params.length}`);
    }
    params.push(limit + 1);
    const dir = start.order === "ascending" ? "ASC" : "DESC";
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.submissions}
       WHERE ${clauses.join(" AND ")}
       ORDER BY id ${dir}
       LIMIT $${params.length}`,
      params,
    );
    return makePage(
      res.rows.map((r) => JSON.parse(r.record) as SubmissionRecord),
      limit,
      start.order,
    );
  }

  async submissionByRequest(
    conversationId: ConversationId,
    requestId: string,
    _context: Context,
  ): Promise<SubmissionRecord | undefined> {
    this.assertOpen();
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.submissions}
       WHERE namespace = $1 AND conversation_id = $2 AND request_id = $3`,
      [this.namespace, conversationId, requestId],
    );
    const row = res.rows[0];
    return row ? (JSON.parse(row.record) as SubmissionRecord) : undefined;
  }

  async findDocument(
    address: DocumentAddress,
    at: DocumentPoint,
    _context: Context,
  ): Promise<DocumentRecord | undefined> {
    this.assertOpen();
    const parts = addressParts(address);
    const sql =
      at === "current"
        ? `SELECT record FROM ${this.tables.documents}
           WHERE namespace = $1 AND kind = $2 AND scope_kind = $3 AND owner_id = $4
             AND family = $5 AND key_value = $6 AND retired_at IS NULL
           ORDER BY created_at DESC LIMIT 1`
        : `SELECT record FROM ${this.tables.documents}
           WHERE namespace = $1 AND kind = $2 AND scope_kind = $3 AND owner_id = $4
             AND family = $5 AND key_value = $6
             AND created_at <= $7 AND (retired_at IS NULL OR retired_at > $8)
           ORDER BY created_at DESC LIMIT 1`;
    const params: unknown[] = [
      this.namespace,
      parts.kind,
      parts.scopeKind,
      parts.ownerId,
      parts.family,
      parts.keyValue,
    ];
    if (at !== "current") params.push(at, at);
    const res = await this.pool.query<{ record: string }>(sql, params);
    const row = res.rows[0];
    return row ? (JSON.parse(row.record) as DocumentRecord) : undefined;
  }

  async document(
    id: DocumentId,
    at: DocumentPoint,
    _context: Context,
  ): Promise<StoredDocument | undefined> {
    this.assertOpen();
    return this.pool.transaction((tx) => this.materializeDocument(tx, id, at));
  }

  async scanDocuments(
    query: DocumentQuery,
    limit: number,
    cursor: Cursor | undefined,
    _context: Context,
  ): Promise<Page<DocumentRecord, Cursor>> {
    this.assertOpen();
    const scope = scopeColumns(query.scope);
    const params: unknown[] = [
      this.namespace,
      scope.scopeKind,
      scope.ownerId,
      cursorAfterId(cursor) ?? -1,
    ];
    const clauses = ["namespace = $1", "scope_kind = $2", "owner_id = $3", "id > $4"];
    if (query.kind !== undefined) {
      params.push(query.kind);
      clauses.push(`kind = $${params.length}`);
    }
    if (query.at === "current") {
      clauses.push("retired_at IS NULL");
    } else {
      params.push(query.at);
      clauses.push(`created_at <= $${params.length}`);
      params.push(query.at);
      clauses.push(`(retired_at IS NULL OR retired_at > $${params.length})`);
    }
    params.push(limit + 1);
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.documents}
       WHERE ${clauses.join(" AND ")}
       ORDER BY id ASC
       LIMIT $${params.length}`,
      params,
    );
    return makePage(
      res.rows.map((r) => JSON.parse(r.record) as DocumentRecord),
      limit,
      "ascending",
    );
  }

  close(_context: Context): Promise<void> {
    if (this.closing === undefined) {
      this.closed = true;
      this.closing = this.closeInternal();
    }
    return this.closing;
  }

  private async closeInternal(): Promise<void> {
    await this.commitQueue.catch(() => {});
    if (this.admittedReads > 0) {
      await new Promise<void>((resolve) => {
        this.readsDrained = resolve;
      });
    }
    if (this.ownsPool && this.pool.close) {
      await this.pool.close();
    }
  }

  private async admitRead<T>(read: () => Promise<T>): Promise<T> {
    this.assertOpen();
    this.admittedReads++;
    try {
      return await read();
    } finally {
      if (--this.admittedReads === 0) {
        this.readsDrained?.();
      }
    }
  }

  private async readConversation(id: ConversationId): Promise<ConversationRecord | undefined> {
    const res = await this.pool.query<{ record: string }>(
      `SELECT record FROM ${this.tables.conversations} WHERE namespace = $1 AND id = $2`,
      [this.namespace, id],
    );
    const row = res.rows[0];
    return row ? (JSON.parse(row.record) as ConversationRecord) : undefined;
  }

  private async materializeDocument(
    tx: PgClientLike,
    id: DocumentId,
    at: DocumentPoint,
  ): Promise<StoredDocument | undefined> {
    const res = await tx.query<{ record: string }>(
      `SELECT record FROM ${this.tables.documents} WHERE namespace = $1 AND id = $2`,
      [this.namespace, id],
    );
    const row = res.rows[0];
    if (!row) return undefined;
    const record = JSON.parse(row.record) as DocumentRecord;
    if (at !== "current" && isCurrentOnly(record)) {
      throw new StorageRequestError(`Document ${id} does not retain historical content`);
    }
    if (!isAliveAt(record, at)) return undefined;

    const upper = at === "current" ? Number.MAX_SAFE_INTEGER : at;
    const baseRes = await tx.query<{
      seq: string | number;
      kind: string;
      version: number;
      content: string;
    }>(
      `SELECT seq, kind, version, content
       FROM ${this.tables.documentRevisions}
       WHERE namespace = $1 AND document_id = $2 AND kind = 'base' AND seq <= $3
       ORDER BY seq DESC LIMIT 1`,
      [this.namespace, id, upper],
    );
    const base = baseRes.rows[0];
    if (!base) {
      throw new Error(`Document ${id} is missing a required base`);
    }
    let value = JSON.parse(base.content) as JsonObject;
    const baseSeq = Number(base.seq);
    const baseVersion = Number(base.version);

    const tailRes = await tx.query<{
      seq: string | number;
      kind: string;
      version: number;
      content: string;
    }>(
      `SELECT seq, kind, version, content
       FROM ${this.tables.documentRevisions}
       WHERE namespace = $1 AND document_id = $2 AND seq > $3 AND seq <= $4
       ORDER BY seq ASC`,
      [this.namespace, id, baseSeq, upper],
    );

    for (const rev of tailRes.rows) {
      if (rev.kind !== "delta" || Number(rev.version) !== baseVersion) {
        throw new Error(`Document ${id} crosses a stored version boundary without a base`);
      }
      value = apply(value, JSON.parse(rev.content) as readonly Op[]) as JsonObject;
    }

    return {
      record,
      version: baseVersion,
      value,
      deltasSinceBase: tailRes.rows.length,
    };
  }

  private candidateNextId(writes: readonly StorageWrite[]): number {
    let nextId = this.nextId;
    for (const write of writes) {
      const id = claimOf(write)?.id;
      if (id !== undefined) {
        nextId = Math.max(nextId, id + 1);
      }
    }
    return nextId;
  }

  private async resolveCopies(tx: PgClientLike, actions: Map<number, DocumentAction>): Promise<void> {
    for (const [id, action] of actions) {
      if (action.copy === undefined) continue;
      try {
        const stored = await this.materializeDocument(tx, action.copy.id, action.copy.at);
        if (stored === undefined) {
          throw new Error(`Fork source document ${action.copy.id} cannot be read`);
        }
        const create = action.create!;
        if (
          stored.record.scope.kind !== "conversation" ||
          create.scope.kind !== "conversation" ||
          stored.record.kind !== create.kind ||
          stored.record.key !== create.key ||
          stored.record.history !== create.history ||
          stored.record.fork !== create.fork
        ) {
          throw new Error(`Fork source document ${action.copy.id} does not match the copied record`);
        }
        action.content = { kind: "base", version: stored.version, value: stored.value };
      } catch (error) {
        throw new Error(`Document copy ${id} was rejected`, { cause: error });
      }
    }
  }

  private assertOpen(): void {
    if (this.closed) {
      throw new Error("PostgresStorage is closed");
    }
  }
}
