const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const ts = require('typescript');

const moduleUnderTest = { exports: {} };
new Function(
  'module',
  'exports',
  ts.transpileModule(
    fs.readFileSync('frontend/src/core/turn-command.ts', 'utf8'),
    {
      compilerOptions: {
        module: ts.ModuleKind.CommonJS,
        target: ts.ScriptTarget.ES2022,
      },
    },
  ).outputText,
)(moduleUnderTest, moduleUnderTest.exports);

const {
  buildTurnSubmitRequest,
  buildTurnOperationRequest,
  resumeCtxInputUpdate,
} = moduleUnderTest.exports;

const SNAPSHOT = { model: 'kimi-k3', toolsLabel: 'Tools' };

test('an uploaded image uses its durable ref within the turn storage budget', () => {
  const base64 = 'A'.repeat(4_500_000);
  const uploaded = {
    base64, preview: `data:image/png;base64,${base64}`,
    mediaType: 'image/png', url: '/api/images/uploaded.png',
  };
  const input = { images: [uploaded] };
  const message = { text: 'Describe this', images: [uploaded] };
  const request = buildTurnSubmitRequest(input, {}, { message });
  assert.ok(Buffer.byteLength(JSON.stringify({ inputTurn: input, message })) > 8_384_512);
  assert.ok(Buffer.byteLength(JSON.stringify(request)) < 1024);
  assert.deepEqual(request.message.images[0], {
    preview: uploaded.url, mediaType: uploaded.mediaType, url: uploaded.url,
  });
  assert.deepEqual(request.inputTurn.images[0], request.message.images[0]);
  assert.equal(uploaded.base64, base64, 'the pending draft remains retryable');
});

test('an image without a durable upload keeps its inline fallback', () => {
  const image = { base64: 'ABC', preview: 'data:image/png;base64,ABC' };
  const request = buildTurnSubmitRequest(null, {}, { message: { images: [image] } });
  assert.deepEqual(request.message.images[0], image);
});

test('continue with live context sends an integer input-projection fence', () => {
  const inputUpdate = resumeCtxInputUpdate(SNAPSHOT);
  assert.deepEqual(inputUpdate, {
    contextSnapshot: { blockId: 'turn-context', snapshot: SNAPSHOT },
  });
  const request = buildTurnOperationRequest(
    { conversationId: 'conv-a', projectionRevision: 4 },
    'continue',
    { model: 'kimi-k3' },
    {
      commandId: 'continue:turn-a:4',
      inputUpdate,
      expectedInputProjectionRevision: 7,
    },
  );
  assert.equal(request.expectedProjectionRevision, 4);
  assert.equal(request.expectedInputProjectionRevision, 7);
  assert.equal(typeof request.expectedInputProjectionRevision, 'number');
  assert.ok(Number.isInteger(request.expectedInputProjectionRevision));
  assert.equal(
    JSON.parse(JSON.stringify(request)).expectedInputProjectionRevision,
    7,
  );
});

test('checkpoint resume forwards the exact server-offered anchor', () => {
  const anchor = {type: 'tool_checkpoint', keptToolRounds: 2, retainedToolRoundPositions: [0, 1]};
  const request = buildTurnOperationRequest(
    {conversationId: 'conv-a', projectionRevision: 8},
    'checkpoint_resume', {model: 'fallback'},
    {commandId: 'recovery-command', resumeAnchor: anchor},
  );
  assert.equal(request.resumeAnchor, anchor);
  assert.equal(request.expectedProjectionRevision, 8);
  assert.equal(request.commandId, 'recovery-command');
});

test('continue derives the advertised anchor from the turn settlement', () => {
  const request = buildTurnOperationRequest(
    {
      conversationId: 'conv-a', projectionRevision: 4,
      settlement: { resumeOptions: [
        { operation: 'checkpoint_resume', anchor: { type: 'tool_checkpoint', keptToolRounds: 1 } },
        { operation: 'continue', anchor: { type: 'replay_only', contentChars: 0 } },
      ] },
    },
    'continue',
    { model: 'kimi-k3' },
    { commandId: 'continue:turn-a:4' },
  );
  assert.deepEqual(request.resumeAnchor, { type: 'replay_only', contentChars: 0 });
});

test('checkpoint resume derives the matching advertised anchor, not the first offer', () => {
  const request = buildTurnOperationRequest(
    {
      conversationId: 'conv-a', projectionRevision: 8,
      settlement: { resumeOptions: [
        { operation: 'continue', anchor: { type: 'replay_only', contentChars: 0 } },
        { operation: 'checkpoint_resume', anchor: { type: 'tool_checkpoint', keptToolRounds: 2 } },
      ] },
    },
    'checkpoint_resume',
    { model: 'fallback' },
    { commandId: 'ckpt:turn-a:8' },
  );
  assert.deepEqual(request.resumeAnchor, { type: 'tool_checkpoint', keptToolRounds: 2 });
});

test('an explicit resume anchor wins over the advertised settlement anchor', () => {
  const explicit = { type: 'tool_checkpoint', keptToolRounds: 1 };
  const request = buildTurnOperationRequest(
    {
      conversationId: 'conv-a', projectionRevision: 8,
      settlement: { resumeOptions: [
        { operation: 'checkpoint_resume', anchor: { type: 'tool_checkpoint', keptToolRounds: 9 } },
      ] },
    },
    'checkpoint_resume',
    { model: 'fallback' },
    { commandId: 'recovery-command', resumeAnchor: explicit },
  );
  assert.equal(request.resumeAnchor, explicit);
});

test('regenerate never derives a resume anchor, and a missing offer invents none', () => {
  const regenerated = buildTurnOperationRequest(
    {
      conversationId: 'conv-a', projectionRevision: 4,
      settlement: { resumeOptions: [{ operation: 'regenerate', anchor: { type: 'turn_start' } }] },
    },
    'regenerate',
    { model: 'kimi-k3' },
    { commandId: 'regen:turn-a:4' },
  );
  assert.ok(!('resumeAnchor' in regenerated));
  const unoffered = buildTurnOperationRequest(
    { conversationId: 'conv-a', projectionRevision: 4, settlement: { resumeOptions: [] } },
    'continue',
    { model: 'kimi-k3' },
    { commandId: 'continue:turn-a:4' },
  );
  assert.ok(!('resumeAnchor' in unoffered));
});

test('resume inputUpdate without a fence still serializes as integer 0', () => {
  const request = buildTurnOperationRequest(
    { conversationId: 'conv-a', projectionRevision: 2 },
    'continue',
    { model: 'kimi-k3' },
    {
      commandId: 'continue:turn-a:2',
      inputUpdate: resumeCtxInputUpdate(SNAPSHOT),
    },
  );
  assert.equal(request.expectedInputProjectionRevision, 0);
  assert.ok(!Object.values(request).some((value) => value === undefined));
  assert.equal(
    JSON.parse(JSON.stringify(request)).expectedInputProjectionRevision,
    0,
  );
});

test('resumeCtxInputUpdate omits the patch when no live snapshot exists', () => {
  assert.equal(resumeCtxInputUpdate(null), null);
  assert.equal(resumeCtxInputUpdate(['not-an-object']), null);
});
