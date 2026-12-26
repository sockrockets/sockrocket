const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const source = fs.readFileSync('merlin/webui/sockrocket.asp', 'utf8');
const code = source.slice(source.indexOf('function newRequestId('), source.indexOf('function apiKscRequest(')) +
  source.slice(source.indexOf('function nextProbeOrder('), source.indexOf('function clearAddNodeSecrets'));
const timers = [], requests = [], button = {};
let renders = 0;
const state = {nodes: [{test_id:'0-abc'}, {test_id:'1-abc'}], lat:{}};
const context = vm.createContext({SR_STATE:state, Uint8Array, inspectedNodeKey:null,
 window:{crypto:require('node:crypto').webcrypto}, nodeViewKey:n=>n.test_id,
 srElement:()=>button, saveSpeedTests(){}, renderNodes(){renders++;}, renderChrome(){},
 srShowMsg(){}, setTimeout:cb=>{timers.push(cb);return timers.length;}, clearTimeout(){},
 srApi:(action,data,ok,fail)=>requests.push({action,data,ok,fail})});
vm.runInContext(code+';testAllNodes();',context);
assert.equal(requests[0].action,'speedtest_start');
assert.match(requests[0].data.request_id,/^[0-9a-f]{32}$/);
requests.shift().ok({ok:true,job:{state:'running',completed:0,total:2,results:[]}});
assert.equal(requests[0].action,'speedtest_job');
const partial={state:'running',completed:1,total:2,results:[{key:'0-abc',latency:10}]};
requests.shift().ok({ok:true,job:partial});
assert.equal(state.lat[0],10);
assert.equal(state.testingAll,true);
const finished={state:'finished',completed:2,total:2,results:[{key:'0-abc',latency:10},{key:'1-abc',latency:-1,failure:'tls handshake failed'}]};
timers.shift()();requests.shift().ok({ok:true,job:finished});
assert.equal(state.lat[1],-1);assert.equal(state.testingAll,false);
vm.runInContext(source.slice(source.indexOf('function latText('),source.indexOf('var srMsgTimer')),context);
assert.equal(context.latText(state.lat[1],state.nodes[1]),'TLS 握手失败');
assert.equal(context.latText(-1,{}),'测速失败'); // Older results have no cause.
assert.equal(context.latText(-1,{probeFailure:'timeout'}),'超时');
// A fresh page attaches by polling, never relaunches the batch.
vm.runInContext(code+';pollSpeedTestJob();',context);
assert.equal(requests[0].action,'speedtest_job');
requests.shift().ok({ok:true,job:finished});
assert.equal(state.lat[0],10);
assert.ok(renders<=4);
console.log('PASS: one backend batch, duplicate identities, failures, bounded rendering, reload reattachment');

// A subscription refresh can replace a node before either side observes the new list.
context.testNode(0);
let probe = requests.shift();
assert.equal(probe.action, 'speedtest_node');
assert.equal(probe.data.expected_id, '0-abc');
probe.ok({ok:true, test_id:'0-replacement', latency:75});
assert.equal(state.lat[0], 10, 'a response for another node cannot overwrite an existing score');
context.testNode(0);
requests.shift().ok({ok:false, msg:'list changed'});
assert.equal(state.lat[0], 10, 'a stale selection is not a failed measurement');
context.testNode(0);
state.nodes[0] = {test_id:'0-replacement'};
requests.shift().ok({ok:true, test_id:'0-abc', latency:75});
assert.equal(state.lat[0], 10, 'the original node was replaced during the probe');
context.testNode(0);
requests.shift().ok({ok:true, test_id:'0-replacement', latency:42});
assert.equal(state.lat[0], 42);
context.testNode(0);
requests.shift().ok({ok:false, test_id:'0-replacement', latency:-1, failure:'timeout'});
assert.equal(state.lat[0], -1);
assert.equal(state.nodes[0].probeFailure, 'timeout');
console.log('PASS: single probes check request, current row and response identity');

// Recreate the whole page with the same sessionStorage. Only the router RPC
// and DOM are mocked, including delayed responses from the preceding batch.
function openPage(sessionStorage) {
  const pending = [], state = {nodes: [], lat: {}, status: {}}, elements = {};
  let renders = 0;
  const ui = vm.createContext({
    SR_STATE: state, sessionStorage, window: context.window, nodeViewKey: n => n.test_id,
    srElement: id => elements[id] ||= {showModal() { this.open = true; }},
    renderNodes() { renders++; }, renderChrome() {}, srShowMsg() {},
    setTimeout: () => 1, clearTimeout() {},
    srApi: (action, data, ok, fail) => pending.push({action, data, ok, fail})
  });
  function take(action) {
    const request = pending.shift();
    assert.equal(request?.action, action);
    return request;
  }
  vm.runInContext(source.slice(source.indexOf('function latText('), source.indexOf('var srMsgTimer')) +
    source.slice(source.indexOf('var savedSpeedTests ='), source.indexOf('function renderNodes()')) +
    source.slice(source.indexOf('function nodeSubscriptionList('), source.indexOf('function nextProbeOrder(')) + code, ui);
  function catalog(keys = ['a', 'b']) {
    ui.srLoadNodes();
    take('node_details').ok({nodes: keys.map(test_id => ({test_id}))});
  }
  catalog();
  return {ui, state, take, catalog, renders: () => renders};
}
for (const legacy of [false, true]) {
  const stamp = t => legacy ? {} : {started_at_us: 1800000000000000 + t};
  let cache;
  const storage = {getItem: () => cache, setItem: (_, value) => {cache = value;}};
  const page = openPage(storage), {ui, state, take} = page;
  const oldPoll = take('speedtest_job');
  ui.testNode(1);
  const slowSingle = take('speedtest_node');
  ui.testAllNodes();
  const launch = take('speedtest_start');
  const job = {id:'job1', request_id:launch.data.request_id, ...stamp(2),
    state:'running', completed:0, total:2, results:[]};
  launch.ok({ok:true, job});
  oldPoll.ok({ok:true, job:{state:'finished', results:[{key:'a', latency:99}]}});
  assert.equal(state.testingAll, true, 'a late page-load poll cannot finish the new batch');
  assert.equal(state.lat[0], undefined);
  job.results.push({key:'b', latency:23});
  job.completed++;
  take('speedtest_job').ok({ok:true, job});
  slowSingle.ok({ok:false, test_id:'b', latency:-1, failure:'timeout', ...stamp(1)});
  assert.equal(state.lat[1], 23, 'a slow earlier single cannot undo a newer batch score');
  ui.testNode(0);
  take('speedtest_node').ok({ok:true, test_id:'a', latency:35, ...stamp(3)});
  page.catalog();
  job.results.push({key:'a', latency:-1, failure:'timeout'});
  job.completed++;
  job.state = 'finished';
  const before = page.renders();
  ui.pollSpeedTestJob();
  take('speedtest_job').ok({ok:true, job});
  assert.equal(state.lat[0], 35, 'finishing the old batch cannot replace a newer single');
  assert.equal(state.testingAll, false);
  assert.equal(page.renders(), before, 'a repeated result needs no list rebuild');
  const reload = openPage(storage);
  reload.take('speedtest_job').ok({ok:true, job});
  assert.equal(reload.state.lat[0], 35, 'reattaching after reload keeps the latest single');
  assert.equal(reload.state.nodes[0].probeFailure, undefined);
  assert.equal(reload.state.lat[1], 23);
  reload.ui.applySpeedTestJob({...job, request_id:'other-tab', ...stamp(4)});
  assert.equal(reload.state.lat[0], legacy ? 35 : -1, 'only a demonstrably newer external job wins');
  reload.ui.applySpeedTestJob(job);
  assert.equal(reload.state.lat[0], legacy ? 35 : -1);
  reload.ui.testNode(0);
  reload.take('speedtest_node').ok({ok:true, test_id:'a', latency:12, ...stamp(5)});
  assert.equal(reload.state.lat[0], 12, 'launch order continues after reload');
}
const oldStorage = {getItem: () => JSON.stringify({results:[{key:'a', latency:31}]}), setItem() {}};
const oldPage = openPage(oldStorage);
oldPage.take('speedtest_job').ok({ok:true, job:{state:'finished', results:[{key:'a',latency:-1},{key:'b',latency:9}]}});
assert.equal(oldPage.state.lat[0], 31);
assert.equal(oldPage.state.lat[1], 9, 'a legacy job can still fill a missing result');
assert.equal(oldPage.ui.probeDetailText(1), '9ms', 'a legacy job cannot establish its actual path');
console.log('PASS: result ordering across overlapping requests, repeated polls, page reload and legacy routers');

{
  let cache, writes = 0;
  const storage = {getItem: () => cache, setItem: (_, value) => {cache = value; writes++;}};
  const page = openPage(storage), {ui, state, take} = page;
  take('speedtest_job').ok({ok:true, job:{state:'idle'}});
  ui.testAllNodes('http');
  const launch = take('speedtest_start');
  const job = {state:'running', request_id:launch.data.request_id, started_at_us:100,
    completed:0, total:2, results:[]};
  launch.ok({ok:true, job});
  const pendingPoll = take('speedtest_job');
  ui.testNode(0);
  take('speedtest_node').ok({ok:true, test_id:'a', path:'tcp', latency:17, started_at_us:110});
  ui.inspectNode(0);
  const detail = ui.srElement('detail-latency');
  assert.equal(detail.textContent, 'TCP 17ms');
  const before = page.renders();
  job.results.push({key:'a', path:'http', latency:-1, failure:'timeout'});
  job.completed++;
  pendingPoll.ok({ok:true, job});
  assert.equal(page.renders(), before, 'a new result for the other path needs no list rebuild');
  assert.equal(detail.textContent, 'TCP 17ms · HTTP 超时', 'the open dialog updates during a batch');
  assert.equal(state.lat[0], 17);
  assert.equal(state.nodes[0].probeFailure, undefined);
  page.catalog(['b', 'a']);
  assert.equal(ui.probeDetailText(0), '未测速');
  assert.equal(ui.probeDetailText(1), detail.textContent, 'catalog refresh restores both paths by identity');
  const beforeReload = writes;
  const reload = openPage(storage);
  reload.take('speedtest_job').ok({ok:true, job});
  assert.equal(reload.state.testingAll, true);
  assert.equal(reload.ui.probeDetailText(0), detail.textContent);
  assert.equal(writes, beforeReload, 'polling a restored batch does not rewrite cached results');
  reload.ui.testNode(0);
  reload.take('speedtest_node').ok({ok:false, test_id:'a', path:'tcp', latency:-1, failure:'unreachable', started_at_us:120});
  job.state = 'finished';
  reload.ui.applySpeedTestJob(job);
  reload.ui.testAllNodes();
  const quick = reload.take('speedtest_start');
  assert.equal(quick.data.mode, 'tcp');
  const mixed = {state:'running', request_id:quick.data.request_id, started_at_us:130, results:[]};
  quick.ok({ok:true, job:mixed});
  mixed.state = 'finished';
  mixed.results.push({key:'a', path:'http', latency:37}, {key:'b', path:'tcp', latency:5});
  reload.take('speedtest_job').ok({ok:true, job:mixed});
  reload.ui.applySpeedTestJob(job);
  assert.equal(reload.ui.probeDetailText(0), 'HTTP 37ms · TCP 节点不可达', 'actual probe path overrides requested mode');
  assert.equal(reload.state.lat[0], 37, 'an older HTTP job cannot undo the new HTTP measurement');
  assert.equal(reload.ui.probeDetailText(1), 'TCP 5ms');
  reload.ui.testAllNodes();
  const retry = reload.take('speedtest_start');
  retry.ok({ok:true, existing:true, job:{...mixed, request_id:retry.data.request_id, started_at_us:140}});
  // catalog() expects node_details as the very next RPC.
  reload.catalog(['replacement', 'b']);
  assert.equal(reload.ui.probeDetailText(0), '未测速');
}
console.log('PASS: per-path probe history, active dialog, identity changes and in-progress reattachment');

context.confirm = () => true;
vm.runInContext(source.slice(source.indexOf('var nodeSwitchPending'), source.indexOf('function nextProbeOrder(')) +
  source.slice(source.indexOf('function delNode('), source.indexOf('/* ══ Subscriptions')), context);
context.setNode(1);
context.delNode(0);
assert.equal(requests.shift().data.expected_id, state.nodes[1].test_id);
assert.equal(requests.shift().data.expected_id, state.nodes[0].test_id);

// The same exit probe can be launched on either page, independently of per-node measurements.
const toolElements = new Map();
const exitTools = vm.createContext({
  srElement(id) {
    assert.ok(source.includes('id="sr-' + id + '"'), id);
    if (!toolElements.has(id)) toolElements.set(id, {disabled:false, textContent:''});
    return toolElements.get(id);
  },
  srApi:(action, data, ok, fail) => requests.push({action, ok, fail})
});
vm.runInContext(source.slice(source.indexOf('function runExitCheck'), source.indexOf('var diagnosePending')), exitTools);
exitTools.runIpCheck();
exitTools.runIpCheck();
assert.equal(requests.length, 1);
assert.equal(requests[0].action, 'ip_check');
assert.equal(exitTools.srElement('diag-ip-check').disabled, true);
assert.match(exitTools.srElement('home-ip-result').textContent, /正在检查/);
requests.shift().ok({ok:true, ip:'203.0.113.9', country:'示例地区'});
assert.match(exitTools.srElement('home-ip-result').textContent, /203\.0\.113\.9 · 示例地区/);
assert.equal(exitTools.srElement('st-ip').textContent, '203.0.113.9');
assert.equal(exitTools.srElement('diag-ip-check').disabled, false);
exitTools.runSpeedtest();
requests.shift().fail({error_code:'timeout'});
assert.match(exitTools.srElement('home-lat-result').textContent, /失败.*超时/);
assert.equal(exitTools.srElement('st-lat').textContent, '失败');
assert.equal(exitTools.srElement('home-lat-check').disabled, false);
exitTools.runSpeedtest();
requests.shift().ok({ok:true, latency:24});
assert.match(exitTools.srElement('home-lat-result').textContent, /24 ms/);
assert.equal(exitTools.srElement('st-lat').textContent, '24 ms');
exitTools.runIpCheck();
requests.shift().ok({ok:false, msg:'服务已停止'});
assert.match(exitTools.srElement('home-ip-result').textContent, /服务已停止/);
assert.equal(exitTools.srElement('st-ip').textContent, '失败');
console.log('PASS: overview and diagnostics report exit probe results, errors and retries');
