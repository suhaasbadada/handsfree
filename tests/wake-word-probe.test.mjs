import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

test('offline finish verifier accepts the whole command, never a phrase in dictation', () => {
  const probe = fileURLToPath(new URL('../scripts/probe-wake-words.py', import.meta.url));
  const run = spawnSync('python3', ['-B', '-c', `
import runpy
import sys

is_finish = runpy.run_path(sys.argv[1])['is_standalone_finish']
for text in ['Send it', ' SEND IT. ', 'send it!', 'Send it?']:
    assert is_finish(text), repr(text)
for text in ['', 'I will send it tomorrow', 'send it now', 'do not send it',
             'Please send it', 'send it. Tomorrow is fine', 'spend it', 'send, it']:
    assert not is_finish(text), repr(text)
`, probe], { encoding: 'utf8', timeout: 5000 });
  assert.ifError(run.error);
  assert.equal(run.status, 0, run.stderr);
});
