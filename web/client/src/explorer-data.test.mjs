import test from 'node:test';
import assert from 'node:assert/strict';
import {refreshBlockPages, publicationPosition, rawBatchNotice} from './explorer-data.js';

test('poll replaces older loaded states after posting, confirmation and reorg', async () => {
  const loaded = [4,3,2,1].map(number => ({number,state:'sequenced'}));
  for (const state of ['posted','l1_confirmed','sequenced']) {
    const calls = [];
    const actual = await refreshBlockPages(async url => {
      calls.push(url);
      return (url.includes('before=3') ? [2,1] : [4,3]).map(number => ({number,state}));
    },2,loaded);
    assert.deepEqual(actual.map(b=>b.state),[state,state,state,state]);
    assert.deepEqual(calls,['/blocks?limit=2','/blocks?limit=2&before=3']);
  }
});
test('a DA landing counter is never labelled as an L2 block ordinal', () => {
  assert.deepEqual(publicationPosition({number:7,height:900,txid:'tx'}),{height:900,txid:'tx'});
});
test('short byte-budgeted pages do not discard older loaded rows', async () => {
  const rows=await refreshBlockPages(async url=> url.includes('before=8') ? [{number:7}] : url.includes('before=7') ? [] : [{number:8}],20,[{number:8},{number:7}]);
  assert.deepEqual(rows.map(b=>b.number),[8,7]);
});

test('new blocks do not discard the oldest opened boundary after history was exhausted', async () => {
  const loaded=Array.from({length:40},(_,i)=>({number:40-i}));
  const chain=Array.from({length:42},(_,i)=>({number:42-i}));
  const result=await refreshBlockPages(async url=> {
    const q=new URL(url,'https://test').searchParams;
    return chain.filter(b=>!q.has('before') || b.number<Number(q.get('before'))).slice(0,Number(q.get('limit')));
  },20,loaded);
  assert.equal(result[0].number,42);
  assert.equal(result.at(-1).number,1);
  assert.equal(result.length,42);
});
test('raw batch bytes never imply verified validator acceptance', () => {
  assert.match(rawBatchNotice({kind:'batch',verification:'not_checked'}), /have not been verified/);
  assert.match(rawBatchNotice({kind:'batch'}), /have not been verified/);
  assert.equal(rawBatchNotice({kind:'block'}),null);
});

test('initial byte-limited page is shown without fetching the whole count budget', async () => {
  let calls=0;
  const rows=await refreshBlockPages(async()=>{calls++;return [{number:20},{number:19}];},20,[]);
  assert.equal(calls,1);
  assert.equal(rows.length,2);
});
