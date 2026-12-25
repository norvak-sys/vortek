import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createJarvisAdapter, createBrainRouter } from '../prototype/js/brain-adapters.js';
const env = (type, data) => ({ proto:'ferrum.integration.v1', ts:1, id:'turn', source:'evolution-gateway', type, data });
const delta = env('assistant.delta', { text:'Hallo' });
const done = env('assistant.done', { text:'Hallo' });
const make = frames => createJarvisAdapter({
  getClient:()=>({ sse: async (route,body,{onEvent})=>{
    assert.equal(route,'/v1/jarvis/ask');
    assert.equal(body.external,false);
    for(const frame of frames) onEvent(frame);
  }}),isAvailable:()=>true,
});
test('stream must terminate once on the selected turn', async()=>{
  const send = frames=>make(frames).ask('Hallo',{requestId:'turn'});
  for(const frames of [[delta],[{...delta,id:'foreign'},done],[{...delta,source:'fake'},done],
    [delta,done,done],[env('assistant.error',{code:'error'}),done],[env('assistant.delta',{text:3}),done]]){
    await assert.rejects(send(frames));
  }
  assert.equal((await send([delta,done])).done,true);
});
test('JARVIS never falls back to generic gateway',()=>{
  const router=createBrainRouter({adapters:[{id:'gateway',available:()=>true},{id:'demo',available:()=>true}],
    getPreferred:()=> 'jarvis'});
  assert.equal(router.freeTextAvailable(),false);
});
