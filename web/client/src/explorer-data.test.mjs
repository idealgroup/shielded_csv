import test from 'node:test';
import assert from 'node:assert/strict';
import {createBlockRefresh, refreshExplorer, createPublicationLookup, pendingSummary, pendingBundleKey, pendingLive, pendingKeys, pendingState, standsOpen, readPublications, publicationPosition, walletPublication, publicationNotice, bundleParts, sigilParts} from './explorer-data.js';

const rows = (tip, oldest = 1, state = 'sequenced') => Array.from({length: tip - oldest + 1}, (_, i) => ({number: tip - i, state}));
const pageFrom = (chain, url, byteLimit = Infinity) => {
  const q = new URL(url, 'https://test').searchParams;
  return chain.filter(b => !q.has('before') || b.number < Number(q.get('before'))).slice(0, Math.min(Number(q.get('limit')), byteLimit));
};

test('bounded polls eventually refresh older opened states after posting, confirmation and reorg', async () => {
  let loaded = rows(8);
  for (const state of ['posted', 'l1_confirmed', 'sequenced']) {
    const calls = [];
    const refresh = createBlockRefresh(async url => {
      calls.push(url);
      return pageFrom(rows(8, 1, state), url);
    }, 2);
    for (let i = 0; i < 3; i++) {
      const before = calls.length;
      loaded = (await refresh(loaded)).blocks;
      assert.equal(calls.length - before, 2);
    }
    assert.deepEqual(loaded.map(b => b.state), Array(8).fill(state));
    assert.deepEqual(calls, [
      '/blocks?limit=2', '/blocks?limit=2&before=7',
      '/blocks?limit=2', '/blocks?limit=2&before=5',
      '/blocks?limit=2', '/blocks?limit=2&before=3',
    ]);
  }
});

test('poll request count stays fixed for hundreds of opened pages', async () => {
  let calls = 0;
  const refresh = createBlockRefresh(async url => { calls++; return pageFrom(rows(5000), url); }, 20);
  let loaded = rows(5000);
  for (let poll = 0; poll < 100; poll++) {
    const before = calls;
    loaded = (await refresh(loaded)).blocks;
    assert.equal(calls - before, 2);
    assert.equal(loaded.length, 5000);
  }
});

test('short byte-budgeted history pages advance by their returned cursor', async () => {
  const calls = [];
  const refresh = createBlockRefresh(async url => { calls.push(url); return pageFrom(rows(8, 1, 'posted'), url, 1); }, 20);
  let loaded = rows(8);
  for (let i = 0; i < 7; i++) loaded = (await refresh(loaded)).blocks;
  assert.deepEqual(loaded, rows(8, 1, 'posted'));
  assert.equal(calls.at(-1), '/blocks?limit=20&before=2');
});

test('new blocks do not discard the oldest opened boundary after history was exhausted', async () => {
  const refresh = createBlockRefresh(async url => pageFrom(rows(42), url), 20);
  const {blocks} = await refresh(rows(40));
  assert.deepEqual(blocks, rows(42));
});

test('a large tip jump catches up over bounded polls without showing a disconnected range', async () => {
  let loaded = rows(40);
  let calls = 0;
  const refresh = createBlockRefresh(async url => { calls++; return pageFrom(rows(140), url); }, 20);
  for (let i = 0; i < 3; i++) {
    const before = calls;
    const result = await refresh(loaded);
    assert.equal(calls - before, 2);
    if (i < 2) {
      assert.equal(result.catchingUp, true);
      assert.equal(result.blocks, loaded, 'keep the previous contiguous range while catching up');
    } else {
      assert.equal(result.catchingUp, false);
      loaded = result.blocks;
    }
  }
  assert.deepEqual(loaded, rows(140));
});

test('a disappearing catch-up range is surfaced and retried without discarding opened history', async () => {
  let available = true;
  const loaded = rows(3);
  const refresh = createBlockRefresh(async url => {
    if (!url.includes('before=')) return rows(20, 19);
    return available ? rows(18, 17) : [];
  }, 2);
  assert.equal((await refresh(loaded)).catchingUp, true);
  available = false;
  await assert.rejects(refresh(loaded), /could not be connected/);
  available = true;
  assert.equal((await refresh(loaded)).catchingUp, true);
  assert.deepEqual(loaded, rows(3));
});

test('reorgs replace covered ordinals and remove rolled-back tips without duplicate rows', async () => {
  const refresh = createBlockRefresh(async url => pageFrom(rows(6, 1, 'replaced'), url), 2);
  let loaded = rows(8);
  for (let i = 0; i < 2; i++) loaded = (await refresh(loaded)).blocks;
  assert.deepEqual(loaded, rows(6, 1, 'replaced'));
});

test('initial byte-limited page is shown without fetching the whole count budget', async () => {
  let calls = 0;
  const refresh = createBlockRefresh(async () => { calls++; return [{number:20},{number:19}]; }, 20);
  const result = await refresh([]);
  assert.equal(calls, 1);
  assert.deepEqual(result, {blocks: [{number:20},{number:19}], catchingUp:false});
});

test('advancing tip never pulls unopened older rows into the loaded window', async () => {
  let loaded = rows(100, 98);
  let chain = loaded;
  let calls = 0;
  const refresh = createBlockRefresh(async url => { calls++; return pageFrom(chain, url); }, 3);
  for (let tip = 101; tip <= 160; tip++) {
    chain = rows(tip);
    const before = calls;
    loaded = (await refresh(loaded)).blocks;
    assert.ok(calls - before <= 2);
    assert.equal(loaded.at(-1).number, 98);
    assert.equal(loaded.length, tip - 97);
  }
});

test('a DA landing counter is never labelled as an L2 block ordinal', () => {
  assert.deepEqual(publicationPosition({number:7,height:900,txid:'tx'}), {height:900,txid:'tx'});
});

test('L1 lookup retains its block number', () => {
  assert.deepEqual(publicationPosition({number:7,height:900,txid:'tx'},'l1'), {number:7,height:900,txid:'tx'});
});

test('no server payload kind or self-reported verification authenticates a copied wallet key', () => {
  const nullifier = '11'.repeat(32);
  const forged = {nullifier,commitment:'22'.repeat(32),anchor:'33'.repeat(8),signature:'44'.repeat(64)};
  const compact = {nullifier,commitment:forged.commitment,anchor:forged.anchor,nonce:'44'.repeat(32)};
  const response = '99'.repeat(32);
  const block = {ordinal:1,count:1,root:'66'.repeat(32),signature:'77'.repeat(64),sigils:[forged]};
  // /block is untrusted HTTP JSON just like /bundle. A forged verification
  // field must not promote any of these bytes into wallet-authenticated state.
  for (const verification of [undefined, 'not_checked', 'verified']) {
    for (const payload of [
      {kind:'block', ...block, verification},
      {kind:'batch',verification,count:1,response,blocks:[{ordinal:1,groups:[{anchor:compact.anchor,count:1,sigils:[compact]}],root:block.root,signature:block.signature}]},
      {kind:'bundle',verification,response,groups:[{count:1,sigils:[compact]}]},
    ]) {
      const tokens = bundleParts(payload, new Set([nullifier]));
      assert.equal(tokens.find(t => t.key.startsWith('c-')).title, 'Claimed state commitment');
      assert.equal(tokens.find(t => t.key.startsWith('s-')).title, payload.kind === 'block' ? 'Claimed sigil signature' : 'Claimed signature nonce (R)');
      assert.match(tokens.find(t => t.key.startsWith('n-')).meaning, /does not authenticate/);
      const parts = sigilParts(nullifier,payload);
      assert.equal(parts.find(p => p.key === 'commitment').title, 'Claimed state commitment');
      assert.equal(parts.find(p => p.key === 's')?.title, payload.kind === 'block' ? 'Claimed signature (s)' : undefined);
      if (payload.kind !== 'block') assert.deepEqual(tokens.filter(t => t.key.endsWith('response')).map(t => t.hex), [response]);
      assert.match(publicationNotice(payload), /has not verified/);
      for (const part of [...tokens, ...parts]) {
        assert.ok(!part.title.startsWith('Your'));
        assert.ok(!part.meaning.includes('accepted block'));
      }
    }
  }
  // A batch begins with its first ordinal and its one aggregate response;
  // each block with its body's length: one group of one sigil, with no
  // publisher, signature or response (9 + 112 = 0x79 bytes), then the body.
  const batch = bundleParts({kind:'batch',count:2,response,blocks:[2, 3].map(ordinal => ({ordinal,groups:[{anchor:compact.anchor,count:1,sigils:[compact]}],root:'66'.repeat(32),signature:'77'.repeat(64)}))}, new Set());
  assert.deepEqual(batch.slice(0, 4).map(p => p.text ?? p.hex), ['0200000000000000', response, '79000000', compact.anchor]);
  assert.equal(batch.filter(p => p.title === 'Publisher key' || p.title === 'Bundle signature').length, 0);
  assert.deepEqual(batch.filter(p => p.title === "Validator's signature").map(p => p.key), ['sig-2', 'sig-3']);
  assert.deepEqual(batch.filter(p => p.title === 'Aggregate response').map(p => p.key), ['response']);
  assert.equal(batch.filter(p => p.key.startsWith('len-')).length, 2);
  assert.equal(publicationNotice(null), null);
  assert.equal(publicationNotice(undefined), null);
});

test('Load more during staged catch-up preserves its expanded historical floor', async () => {
  const chain = rows(40);
  const refresh = createBlockRefresh(async url => pageFrom(chain, url), 2);
  let loaded = rows(20, 19);
  assert.equal((await refresh(loaded)).catchingUp, true);
  // The hook serializes a queued Older blocks press after the poll finishes.
  loaded.push(...rows(18, 17));
  let result;
  for (let i = 0; i < 5; i++) {
    result = await refresh(loaded);
    loaded = result.blocks;
    if (!result.catchingUp) break;
  }
  assert.equal(result.catchingUp, false);
  assert.deepEqual(loaded, rows(40, 17));
});

test('a reorg during catch-up is corrected by the next head refresh', async () => {
  let chain = rows(30);
  const refresh = createBlockRefresh(async url => pageFrom(chain, url), 2);
  let loaded = rows(20);
  assert.equal((await refresh(loaded)).catchingUp, true);
  chain = rows(20, 1, 'replacement');
  const caughtUp = await refresh(loaded);
  assert.equal(caughtUp.catchingUp, false);
  loaded = caughtUp.blocks;
  loaded = (await refresh(loaded)).blocks;
  assert.equal(loaded[0].number, 20);
  assert.equal(loaded[0].state, 'replacement');
  assert.equal(loaded.at(-1).number, 1);
});


for (const failedPath of ['/status', '/pending']) {
  test(`a failed ${failedPath} does not discard a history page or skip its cursor`, async () => {
    let loaded = rows(8);
    let status = null;
    let pending = null;
    const calls = [];
    const failure = new Error(`${failedPath} unavailable`);
    const get = async (path) => {
      calls.push(path);
      if (path === failedPath) throw failure;
      if (path === '/status') return {shielded_blocks:8};
      if (path === '/pending') return {queued:['key'],in_flight:null};
      return pageFrom(rows(8,1,'posted'), path);
    };
    const refreshBlocks = createBlockRefresh(get,2);
    const poll = () => refreshExplorer({
      get, refreshBlocks, loaded,
      onBlocks: (result) => { loaded = result.blocks; },
      onStatus: (value) => { status = value; },
      onPending: (value) => { pending = value; },
    });
    await assert.rejects(poll(), (error) => error === failure);
    assert.deepEqual(loaded.slice(0,4), rows(8,5,'posted'), 'apply the refreshed head and history immediately');
    assert.deepEqual(loaded.slice(4), rows(4));
    await assert.rejects(poll(), (error) => error === failure);
    assert.deepEqual(loaded.slice(0,6), rows(8,3,'posted'));
    assert.ok(calls.includes('/blocks?limit=2&before=5'), 'rotation continues after the already-applied historical page');
    assert.deepEqual(status, failedPath === '/status' ? null : {shielded_blocks:8});
    assert.deepEqual(pending, failedPath === '/pending' ? null : {queued:['key'],in_flight:null});
  });

  test(`a completed catch-up survives a failed ${failedPath}`, async () => {
    let loaded = rows(40);
    let catchingUp = false;
    const failure = new Error(`${failedPath} unavailable`);
    const get = async (path) => {
      if (path === failedPath) throw failure;
      if (path === '/status') return {shielded_blocks:140};
      if (path === '/pending') return null;
      return pageFrom(rows(140),path);
    };
    const refreshBlocks = createBlockRefresh(get,20);
    const poll = () => refreshExplorer({
      get, refreshBlocks, loaded,
      onBlocks: (result) => { loaded = result.blocks; catchingUp = result.catchingUp; },
      onStatus: () => {}, onPending: () => {},
    });
    for (let i = 0; i < 3; i++) {
      await assert.rejects(poll(), (error) => error === failure);
      assert.equal(catchingUp, i < 2);
    }
    assert.deepEqual(loaded, rows(140));
    await assert.rejects(poll(), (error) => error === failure);
    assert.equal(catchingUp, false, 'a failed sibling request cannot restart the completed range');
    assert.deepEqual(loaded, rows(140));
  });
}

test('status and pending update when the block refresh fails', async () => {
  let status;
  let pending;
  let appliedBlocks = false;
  const failure = new Error('blocks unavailable');
  await assert.rejects(refreshExplorer({
    get: async (path) => path === '/status' ? {shielded_blocks:3} : {queued:['key']},
    refreshBlocks: async () => { throw failure; }, loaded:rows(3),
    onStatus: (value) => { status = value; },
    onPending: (value) => { pending = value; },
    onBlocks: () => { appliedBlocks = true; },
  }), (error) => error === failure);
  assert.deepEqual(status,{shielded_blocks:3});
  assert.deepEqual(pending,{queued:['key']});
  assert.equal(appliedBlocks,false);
});

test('an early status failure does not release the poll before a delayed block refresh is applied', async () => {
  let release;
  const delayed = new Promise((resolve) => { release = resolve; });
  let appliedBlocks;
  let finished = false;
  const failure = new Error('status unavailable');
  const poll = refreshExplorer({
    get: async (path) => { if (path === '/status') throw failure; return null; },
    refreshBlocks: () => delayed, loaded:rows(3),
    onStatus: () => {}, onPending: () => {},
    onBlocks: (value) => { appliedBlocks = value; },
  });
  const rejected = assert.rejects(poll, (error) => error === failure).then(() => { finished = true; });
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(finished,false);
  assert.equal(appliedBlocks,undefined);
  const refreshed = {blocks:rows(4),catchingUp:false};
  release(refreshed);
  await rejected;
  assert.equal(appliedBlocks,refreshed);
});


for (const responseFirst of [true, false]) {
  for (const sequencing of ['validator', 'l1']) {
    test(`publication answers use the latest ${sequencing} mode when ${responseFirst ? 'lookup' : 'status'} finishes first`, async () => {
      let finish;
      let calls = 0;
      const location = {number:7,height:900,txid:'tx'};
      const lookup = createPublicationLookup(async () => { calls++; return new Promise(resolve => { finish = resolve; }); });
      let mode;
      const read = lookup.read('wallet-key');
      assert.equal(lookup.position('wallet-key', mode), undefined);
      if (responseFirst) {
        finish(location);
        assert.equal(await read, true);
        // This is also the persistent state after a failed /status read:
        // show only the known DA height until a later status poll recovers.
        assert.deepEqual(lookup.position('wallet-key', mode), {height:900,txid:'tx'});
        mode = sequencing;
      } else {
        mode = sequencing;
        finish(location);
        assert.equal(await read, true);
      }
      assert.deepEqual(lookup.position('wallet-key', mode), sequencing === 'l1'
        ? {number:7,height:900,txid:'tx'} : {height:900,txid:'tx'});
      assert.equal(await lookup.read('wallet-key'), false, 'a mode change uses the cached raw answer');
      assert.equal(calls, 1);
    });
  }
}

test('a truncated pending list is a lower bound and is marked partial', () => {
  const bundle = n => ({txids: [], nullifiers: [n]});
  const whole = pendingSummary({queued: ['q'], queued_count: 1, in_flight: bundle('a'), additional_in_flight: [bundle('b')], in_flight_count: 2});
  assert.deepEqual({count: whole.count, atLeast: whole.atLeast, partial: whole.partial}, {count: 3, atLeast: false, partial: false});
  assert.deepEqual(whole.bundles.map(b => b.nullifiers[0]), ['a', 'b']);

  // A ninth bundle is counted by the node and not listed: its size is unknown.
  const cut = pendingSummary({queued: [], queued_count: 0, in_flight: bundle('a'), additional_in_flight: [], in_flight_count: 2});
  assert.deepEqual({count: cut.count, atLeast: cut.atLeast, partial: cut.partial}, {count: 1, atLeast: true, partial: true});

  // The queue's count is exact even when its list is cut.
  const long = pendingSummary({queued: ['q'], queued_count: 150, in_flight: null});
  assert.deepEqual({count: long.count, atLeast: long.atLeast, partial: long.partial}, {count: 150, atLeast: false, partial: true});

  // An older node gives no counts: what it lists is taken as everything.
  const old = pendingSummary({queued: ['q'], in_flight: bundle('a')});
  assert.deepEqual({count: old.count, atLeast: old.atLeast, partial: old.partial}, {count: 2, atLeast: false, partial: false});
});

test('pending bundles that open with the same nullifier have their own keys', () => {
  const dead = {id: 'aa', txids: ['t1'], nullifiers: ['n', 'm']};
  const replacement = {id: 'bb', txids: ['t2'], nullifiers: ['n']};
  assert.notEqual(pendingBundleKey(dead), pendingBundleKey(replacement));
  // A node from before bundles had an id.
  assert.equal(pendingBundleKey({txids: [], nullifiers: ['n']}), 'n');
});

test('an expired sigil in a bundle in flight is not pending', () => {
  const carrier = {id: 'aa', txids: ['t1'], nullifiers: ['n', 'm'], expired: ['n']};
  assert.deepEqual(pendingLive(carrier), ['m']);
  // Its replacement in another bundle is.
  const replacement = {id: 'bb', txids: ['t2'], nullifiers: ['n'], expired: []};
  assert.deepEqual(pendingLive(replacement), ['n']);
  const summary = pendingSummary({queued: [], queued_count: 0, in_flight: carrier, additional_in_flight: [replacement], in_flight_count: 2});
  assert.equal(summary.count, 2);
  assert.equal(summary.bundles.length, 2, 'the carrier is still listed');
  // A node from before `expired`.
  assert.deepEqual(pendingLive({txids: [], nullifiers: ['n']}), ['n']);
});

test('expired keys are not shown as pending and are never looked up', () => {
  const carrier = {id: 'aa', txids: [], nullifiers: ['n', 'm'], expired: ['n', 'm']};
  const replacement = {id: 'bb', txids: ['t2'], nullifiers: ['m'], expired: []};
  const pending = {
    queued: ['q'], queued_count: 1,
    in_flight: carrier, additional_in_flight: [replacement], in_flight_count: 2,
    landed: {n: {txid: 't9', height: 9, number: 4}},
  };
  const keys = pendingKeys(pending);
  assert.deepEqual([...keys.queued], ['q']);
  assert.deepEqual([...keys.flying], ['m']);
  // Every listed key suppresses a lookup, expired or not, broadcast or not.
  assert.deepEqual([...keys.listed].sort(), ['m', 'n', 'q']);
  assert.equal(keys.landed.n.txid, 't9');
  // One queued sigil and one live sigil in flight.
  assert.equal(pendingSummary(pending).count, 2);

  assert.equal(pendingState(keys, 'm', false), 'In the mempool');
  assert.equal(pendingState(keys, 'q', false), 'Preconfirmed');
  assert.equal(pendingState(keys, 'n', false), 'Expired');
  assert.equal(pendingState(keys, 'z', false), 'Not landed yet');
  // With the lists cut short, its replacement may be among what is left out.
  assert.equal(pendingState(keys, 'n', true), 'Not located yet');
  assert.equal(pendingState(keys, 'z', true), 'Not located yet');
  assert.equal(pendingState(keys, 'm', true), 'In the mempool');

  // A node from before these fields.
  const old = pendingKeys({queued: ['q'], in_flight: {txids: [], nullifiers: ['n']}});
  assert.deepEqual([[...old.queued], [...old.flying], [...old.listed].sort(), old.landed], [['q'], ['n'], ['n', 'q'], {}]);
});

test('a wallet link does not read a publication the reader did not open', () => {
  // The linked row, located by a loaded block or the wallet's own lookup.
  assert.equal(standsOpen('n', 'n', null, false), true);
  // Located only by the shared replacement location: not until it is chosen.
  assert.equal(standsOpen('n', 'n', null, true), false);
  assert.equal(standsOpen('n', 'n', 'n', true), true);
  assert.equal(standsOpen('n', 'm', 'm', true), false);
});

test('a listed key shows only the carrier of its current replacement', () => {
  const earlier = {txid: 'earlier', height: 1, number: 1};
  const replacement = {txid: 'replacement', height: 5, number: 4};
  const loaded = {n: earlier};
  const lookup = {position: () => earlier};
  const expired = {id: 'a', txids: [], nullifiers: ['n'], expired: ['n']};
  const pending = {in_flight: expired, landed: {n: replacement}};
  const where = (view) => walletPublication(pendingKeys(view), 'n', loaded, lookup, 'l1');
  assert.deepEqual(where(pending), replacement);
  assert.equal(where({...pending, landed: {}}), undefined);
  assert.equal(where({...pending, queued: ['n']}), undefined);
  assert.equal(where({...pending, additional_in_flight: [{id: 'b', nullifiers: ['n']}]}), undefined);
  assert.deepEqual(where({}), earlier);
});

test('a pending list not read yet is partial', () => {
  assert.equal(pendingSummary({queued: [], in_flight: null, unread: true}).partial, true);
  assert.equal(pendingSummary({queued: [], in_flight: null}).partial, false);
});

test('a stopped lookup run sends no further nullifier', async () => {
  const sent = [];
  let release;
  const get = path => {
    sent.push(path);
    return new Promise(resolve => { release = () => resolve({txid: 't', height: 1, number: 1}); });
  };
  let stopped = false;
  let read = 0;
  const run = readPublications(createPublicationLookup(get), ['a', 'b'], () => stopped, () => read++);
  await Promise.resolve();
  assert.deepEqual(sent, ['/publication/a']);
  // A truncated pending list arrives while the first answer is in the air.
  stopped = true;
  release();
  await run;
  assert.deepEqual(sent, ['/publication/a']);
  assert.equal(read, 1, 'the answer already asked for is kept');
});

test('status and blocks are applied while /pending is still waiting, and every read carries the poll signal', async () => {
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  const signals = [];
  const applied = [];
  const signal = new AbortController().signal;
  const get = (path, given) => {
    signals.push([path.replace(/\?.*/, ''), given]);
    if (path === '/pending') return held;
    return Promise.resolve(path === '/status' ? {shielded_blocks:2} : rows(2));
  };
  let finished = false;
  const poll = refreshExplorer({
    get, signal, refreshBlocks: createBlockRefresh(get,20), loaded: [],
    onStatus: () => applied.push('status'),
    onBlocks: () => applied.push('blocks'),
    onPending: () => applied.push('pending'),
  }).then(() => { finished = true; });
  for (let i = 0; i < 5; i++) await Promise.resolve();
  assert.deepEqual(applied.sort(), ['blocks','status']);
  assert.equal(finished, false, 'the poll stays in flight until /pending settles');
  release({queued:[]});
  await poll;
  assert.deepEqual(applied.at(-1), 'pending');
  assert.deepEqual(signals.map(([path]) => path).sort(), ['/blocks','/pending','/status']);
  assert.equal(signals.every(([, given]) => given === signal), true);
});
