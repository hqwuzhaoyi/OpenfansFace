"""Test-only old result seeding. Production worker publishes solely through Rust."""
import json
from pathlib import Path
import tempfile
import time
from processing_logic import evaluate_stage
from processing_store import GUARD, guard, evidence_flags, event, close_run

def finish(con, task, data, next_stage=None):
    database = Path(con.execute('PRAGMA database_list').fetchone()[2]).resolve()
    root = database.parent.parent
    if not root.is_relative_to(Path(tempfile.gettempdir()).resolve()) or (root / '.processing-fixture').read_text() != 'isolated processing fixture':
        raise RuntimeError('fixture publisher requires a marked temporary database')
    if next_stage is None:
        evaluated = evaluate_stage(root, task, data)
        data, next_stage = evaluated['data'], evaluated['next_stage']
    result = con.execute(f'UPDATE tasks SET data=?,stage=?,error=NULL,next_retry=0,updated_at=? WHERE {GUARD}',
                         (json.dumps(data, ensure_ascii=False), next_stage, time.time(), *guard(task)))
    if result.rowcount:
        flags = evidence_flags(data)
        con.execute('''UPDATE batch_items SET text_done=?,face_required=?,face_done=?,face_skipped=?,completed=?,
            completed_at=CASE WHEN ?=1 THEN ? ELSE NULL END WHERE batch_id=? AND vid=? AND completed=0''',
                    (*flags, flags[-1], time.time(), task['batch_id'], task['vid']))
        event(con, task['vid'], 'ready' if next_stage == 'review' else 'stage_complete',
              '分析完成，等待人工确认' if next_stage == 'review' else '文字线索完成，等待人脸分析')
    close_run(con, task, 'done' if result.rowcount else 'superseded')
    con.commit()



def verify_lost_face_publication(fixture, con, vid, runner):
    """Commit once, drop the response, then replay the exact pending body after a human edit."""
    from unittest.mock import patch
    from processing_publication import PublicationError, native, publish_result, recover_publications
    from processing_worker import process_one

    committed = []

    def send_then_disconnect(command, body):
        assert command == 'processing-result' and body['task']['stage'] == 'face'
        result = native(command, body)
        assert result['ok'] is True and result['vid'] == vid
        committed.append((body, result))
        raise PublicationError('lost committed response', operation_id=body['operation_id'], uncertain=True)

    def lost_after_commit(task, base, data, stage):
        with patch('processing_publication.native', side_effect=send_then_disconnect):
            return publish_result(task, base, data, stage)

    try:
        process_one(fixture.base, fixture.media, runner, publisher=lost_after_commit)
    except PublicationError as error:
        assert str(error) == 'lost committed response' and error.status == 503 and error.uncertain is True
        (body, result), = committed
        assert error.operation_id == body['operation_id'] == body['task']['run_id']
    else:
        raise AssertionError('uncertain publication must interrupt the worker')

    directory = fixture.base / 'processing/attempts' / body['operation_id']
    pending, receipt = directory / 'publication.json', directory / 'receipt.json'
    assert json.loads(pending.read_text()) == body and not receipt.exists()

    def check_completion():
        task = con.execute('SELECT * FROM tasks WHERE vid=?', (vid,)).fetchone()
        assert task['stage'] == 'review' and task['face_attempts'] == 1, dict(task)
        assert con.execute('SELECT completed FROM batch_items WHERE vid=?', (vid,)).fetchone()[0] == 1
        assert con.execute("SELECT COUNT(*) FROM events WHERE kind='ready'").fetchone()[0] == 1
        assert con.execute("SELECT COUNT(*) FROM processing_runs WHERE status='done'").fetchone()[0] == 2
        assert con.execute('SELECT COUNT(*) FROM _face_admin_processing_results').fetchone()[0] == 2
        return task

    check_completion()
    with con:
        con.execute("UPDATE tasks SET manual=1,note='keep human decision' WHERE vid=?", (vid,))
    with patch('processing_publication.native', wraps=native) as replay:
        for _ in range(2):
            recover_publications(fixture.base)
            replay.assert_called_once_with('processing-result', body)
            assert json.loads(receipt.read_text()) == result
            task = check_completion()
            assert task['manual'] == 1 and task['note'] == 'keep human decision'
