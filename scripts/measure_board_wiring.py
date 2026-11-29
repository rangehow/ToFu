#!/usr/bin/env python3
"""Read-only measurement of board <-> dispatch wiring and stale in-progress rows.

Reads the selected storage authority's SQLite file directly (no app import, no
write). It answers the ledger's falsifiable questions on whatever database it
is pointed at:

- dispatch documents with a non-empty ``request.boardTaskKeys``;
- completed board rows linked to an assignment by those keys, by the row's
  typed ``active_dispatch`` blocker, or by task history ``lastAssignmentId``;
- in-progress rows with no live assignment, split into a concrete ``next_action``
  (stale, ready to dispatch), a terminal external-resource limit, and no claim
  at all (ownership unknown);
- whether a live assignment has a real Attempt/Turn event time (the material
  for ``progressEvidence.lastEvidenceAt``).

Board history times and ages are board-write times: this script reports them as
measurement context, never as execution evidence.
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import sys
import time
from collections import Counter

DISPATCH = 'project.dispatch.documents.v2'
PROGRESS = 'project.coordinator.progress.v1'
HISTORY = 'project.coordinator.progress.history.v1'
LIVE_ATTEMPT = ('pending', 'queued', 'running')
# The ledger's "stale" cutoff, kept as the measurement definition; the board
# projection itself uses no age threshold.
LEDGER_STALE_SECONDS = 6 * 60 * 60


def rows(con, namespace):
    for key, value in con.execute(
            'select record_key, value_json from storage_records where namespace=?', (namespace,)):
        try:
            yield key, json.loads(value)
        except (TypeError, ValueError):
            continue


def attempt_rows(con):
    try:
        return {row[0]: {'status': row[1], 'turnId': row[2], 'conversationId': row[3],
                         'createdAt': row[4], 'startedAt': row[5], 'settledAt': row[6]}
                for row in con.execute(
                    'select attempt_id, status, turn_id, conversation_id, created_at, started_at, '
                    'settled_at from storage_generation_attempts')}
    except sqlite3.Error:
        return None


def turn_rows(con, wanted):
    if not wanted:
        return {}
    found = {}
    for conversation_id, turn_id, created_at, updated_at in con.execute(
            'select conversation_id, turn_id, created_at, updated_at from storage_conversation_turns'):
        if (conversation_id, turn_id) in wanted:
            found[conversation_id, turn_id] = max(created_at or 0, updated_at or 0)
    return found


def assignment_time(row, attempts, turns):
    """Newest real Attempt/Turn event of one assignment, or None."""
    if attempts is None:
        return None
    attempt_id = (row.get('execution') or {}).get('attemptId')
    attempt = attempts.get(attempt_id) if attempt_id else None
    stamps = []
    if attempt:
        stamps.extend(value for value in
                      (attempt.get('createdAt'), attempt.get('startedAt'), attempt.get('settledAt'))
                      if type(value) is int and value > 0)
        at = turns.get((attempt.get('conversationId'), attempt.get('turnId')))
        if at:
            stamps.append(at)
    if not stamps:
        created = (row.get('grant') or {}).get('createdAt')
        if type(created) in (int, float) and created > 0:
            stamps.append(int(created * 1000))
    return max(stamps) if stamps else None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--db', required=True, help='SQLite authority file, opened read-only')
    parser.add_argument('--project', help='limit to one canonical project path')
    parser.add_argument('--now', type=float, help='epoch seconds for age (default: now)')
    parser.add_argument('--json', action='store_true', help='machine-readable output')
    parser.add_argument('--rows', action='store_true', help='list every in-progress row')
    args = parser.parse_args(argv)

    con = sqlite3.connect(f'file:{args.db}?mode=ro', uri=True)
    now = time.time() if args.now is None else args.now
    internals = Counter()
    assignments, by_id = [], {}
    for key, envelope in rows(con, DISPATCH):
        internals['namespace_rows'] += 1
        record = envelope.get('record')
        if not isinstance(record, dict) or not isinstance(record.get('request'), dict) \
                or 'id' not in record:
            internals['non_assignment'] += 1
            continue
        assignments.append(record)
        by_id[record['id']] = record
    if args.project:
        assignments = [row for row in assignments
                       if (row.get('request') or {}).get('projectPath') == args.project]
        by_id = {row['id']: row for row in assignments}

    keys_by_task = {}
    for row in assignments:
        for task_key in (row.get('request') or {}).get('boardTaskKeys') or ():
            keys_by_task.setdefault(task_key, []).append(row['id'])

    history = {}
    for key, envelope in rows(con, HISTORY):
        record = envelope.get('value') if 'value' in envelope else envelope
        if isinstance(record, dict) and record.get('key'):
            if args.project and (record.get('scope') or {}).get('projectPath') != args.project:
                continue
            history[record['key']] = record

    attempts = attempt_rows(con)
    wanted = {(item['conversationId'], item['turnId']) for item in (attempts or {}).values()}
    turns = turn_rows(con, wanted)

    totals = Counter()
    completed = Counter()
    active = Counter()
    detail = []
    for key, envelope in rows(con, PROGRESS):
        head = envelope.get('value') if 'value' in envelope else envelope
        if not isinstance(head, dict) or 'board' not in head:
            continue
        if args.project and (head.get('scope') or {}).get('projectPath') != args.project:
            continue
        board, keys = head['board'], head.get('taskKeys') or []
        totals['boards'] += 1
        totals['tasks'] += len(board['tasks'])
        for index, task in enumerate(board['tasks']):
            name = keys[index] if index < len(keys) else None
            if name is None:
                totals['rows_without_key'] += 1
            totals[task['status']] += 1
            record = history.get(name) or {}
            blocker = task.get('blocker') if isinstance(task.get('blocker'), dict) else {}
            blocker_id = blocker.get('assignmentId') if blocker.get('kind') == 'active_dispatch' else None
            keyed = keys_by_task.get(name) or []
            history_id = record.get('lastAssignmentId')
            linked = blocker_id or history_id or (keyed[0] if keyed else None)
            linked_row = by_id.get(linked) if linked else None
            live = bool(linked_row is not None
                        and not (linked_row.get('grant') or {}).get('revoked')
                        and (attempts is None
                             or (attempts.get((linked_row.get('execution') or {}).get('attemptId'), {})
                                 .get('status') in LIVE_ATTEMPT)
                             or (linked_row.get('execution') or {}).get('attemptId') not in (attempts or {})))
            if task['status'] == 'completed':
                completed['total'] += 1
                completed['by_keys'] += bool(keyed)
                completed['by_blocker'] += bool(blocker_id)
                completed['by_history'] += bool(history_id and history_id in by_id)
                completed['any'] += bool(keyed or history_id or blocker_id)
            if task['status'] != 'in_progress':
                continue
            active['total'] += 1
            active['linked'] += bool(linked)
            active['live'] += live
            if linked_row is not None:
                active['has_event_time'] += assignment_time(linked_row, attempts, turns) is not None
            if not live:
                kind = blocker.get('kind')
                limited = kind == 'needs_external_resource' and blocker.get('unavailable') is True
                waited = kind in ('blocked_by_dependency', 'needs_owner_decision') or (
                    kind == 'needs_external_resource' and not limited)
                changed = record.get('changedAt')
                age = (now * 1000 - changed) / 1000 if type(changed) is int else None
                if limited:
                    active['unlinked_limit'] += 1
                elif waited:
                    active['unlinked_waiting'] += 1
                elif kind == 'next_action':
                    active['unlinked_next_action'] += 1
                    if age is not None and age > LEDGER_STALE_SECONDS:
                        active['unlinked_next_action_gt6h'] += 1
                else:
                    active['unlinked_unverified'] += 1
            if args.rows:
                detail.append({
                    'project': (head.get('scope') or {}).get('projectPath'),
                    'title': task['title'], 'key': name, 'blocker': blocker.get('kind'),
                    'assignmentId': linked, 'live': live,
                    'ageHours': round((now * 1000 - record['changedAt']) / 3_600_000, 1)
                    if type(record.get('changedAt')) is int else None})

    nonempty = sum(1 for row in assignments
                   if (row.get('request') or {}).get('boardTaskKeys'))
    result = {
        'dispatch': {'namespace_rows': internals['namespace_rows'],
                     'assignment_documents': len(assignments),
                     'with_board_task_keys': nonempty,
                     'non_assignment_rows': internals['non_assignment'],
                     'attempt_status_readable': attempts is not None},
        'board': {'heads': totals['boards'], 'tasks': totals['tasks'],
                  'completed': totals['completed'], 'in_progress': totals['in_progress'],
                  'pending': totals['pending'], 'cancelled': totals['cancelled'],
                  'rows_without_key': totals['rows_without_key']},
        'completed_linked': dict(completed),
        'in_progress': dict(active),
        'in_progress_detail': detail,
    }
    if args.json:
        print(json.dumps(result, indent=2, ensure_ascii=False))
        return 0
    print(f"dispatch namespace rows: {result['dispatch']['namespace_rows']} "
          f"(assignment documents {result['dispatch']['assignment_documents']}, "
          f"other rows {result['dispatch']['non_assignment_rows']})")
    print(f"  assignment documents with non-empty request.boardTaskKeys: {nonempty}")
    print(f"  attempt status readable: {result['dispatch']['attempt_status_readable']}")
    print(f"boards: {totals['boards']}, tasks: {totals['tasks']} "
          f"(completed {totals['completed']}, in_progress {totals['in_progress']}, "
          f"pending {totals['pending']}, cancelled {totals['cancelled']})")
    print('completed rows linked to an assignment:')
    for key in ('total', 'by_keys', 'by_blocker', 'by_history', 'any'):
        print(f"  {key}: {completed[key]}/{completed['total']}")
    print('in-progress rows:')
    for key in ('total', 'linked', 'live', 'has_event_time', 'unlinked_next_action',
                'unlinked_next_action_gt6h', 'unlinked_waiting', 'unlinked_limit',
                'unlinked_unverified'):
        print(f"  {key}: {active[key]}")
    for row in detail:
        print(f"  - {row['project']} | {row['title'][:70]} | blocker={row['blocker']} "
              f"| assignment={row['assignmentId']} | live={row['live']} | age={row['ageHours']}h")
    return 0


if __name__ == '__main__':
    sys.exit(main())
