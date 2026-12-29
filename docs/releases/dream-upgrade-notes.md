# Upgrade notes: Dream

These notes are for the first version with [Dream](../dream.md). They apply also if
you leave Dream off.

## What changes in the database

The server moves the schema from version 81 to 114 when it starts:

| Migration | Tables |
|---|---|
| 108 | `entity_name_index`, `entity_name_index_backfill_status` |
| 114 | `derived_keys_by_tenant` |

No existing table or row is changed or removed. The server then reads all entities
once to fill the name index. This can be interrupted and continues at the next
start. Until it is done, looking up an entity by its exact name takes as long as
before.

**There is no way back without a backup.** Older servers refuse the new schema with
`schema downgrade detected`.

## Steps

1. Back up the database.
2. Stop every older server that uses it, on every machine.
3. Start the new version and wait until `/healthz/ready` answers 200.

Do not run old and new servers side by side. A server that was running before the
upgrade does not check the schema again, so it keeps writing:

- It does not add its entities to the name index. Once the index is complete, the
  new servers trust it and store the same entity a second time.
- When it forgets something, it does not remove all of what Dream derived from it.

### Without automatic migrations

With `FERROSA_MIGRATIONS_ENABLED=false`, the server cannot use the database until
the tables exist, and its log says so. As an admin, apply `ddl/108_entity_name_index.cql`,
`ddl/114_derived_count_snapshots.cql` and then the grants for the three tables from
`ddl/100_roles.cql`. Replace `agent_memory` and `ferrosa_user` if yours are named
otherwise.

The name index is filled only by a server that may run migrations. Without one,
looking up an exact name stays as slow as before, and finds the same.

## What else changes, with Dream off too

- **Search order.** Text matches are ranked by the score the database gives them, and
  equal scores by id. The same search can return a different order than before, and
  sometimes a different last result.
- **Reads.** The name, vector and context indexes are always read from the nearest
  replica (`LOCAL_ONE`), whatever `consistency` says. On a database with several nodes, a
  row written a moment ago can be missing from a search.
- **Long texts.** A text longer than eight times `max_input_chars` is embedded from
  eight pieces spread evenly over it instead of from all of it. The pieces go to the
  embedding server in one request. Text search still covers all of it.
- **Turn chains** follow the time a turn was captured, where it is known, instead of the
  time it was stored. The edges say which was used.
- **`ingest_many`** answers with `isError` when some of the entries failed. The reply
  lists which.
- **Same name and type twice.** Storing under a name that two entities share is no longer
  an error. The new text goes to one of them, chosen the same way each time.
- **`stats`.** Entity, edge and derived counts are up to a minute old. Edge and derived
  counts can be `null` until they are first counted.
- **Names** that begin with `turn:` or `notify:` are not compared with those of other
  sessions, as each belongs to one session.
- **Rules** can also use the relationship names in Dream's table, such as `owns` or
  `works_for`.

## If an older server kept running

1. Stop it.
2. Make the new version fill the name index again:

   ```sql
   DELETE FROM agent_memory.entity_name_index_backfill_status
   WHERE source_table = 'entity_store';
   ```

3. Restart the new servers. Entities are found by name again. Those that were
   already stored twice stay. `forget` removes the ones you do not want.
4. If something was forgotten through the older server while Dream was on, search for
   its words and forget what still turns up.
