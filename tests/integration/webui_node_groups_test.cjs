// Group the Merlin node list by subscription using synthetic catalog data only.
const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict');
const source = fs.readFileSync('merlin/webui/sockrocket.asp', 'utf8');
const elements = {}, requests = [];
const element = id => elements[id] ||= {value: '', textContent: '', innerHTML: ''};
const context = vm.createContext({
  srElement: element,
  srApi: (...args) => requests.push(args),
  saveSpeedTests() {}, renderChrome() {},
  nodeLoadError: '',
  SR_STATE: {page: 'nodes', status: {active_node: 0}, lat: {}, nodes: [], nodeSubscriptions: []},
});
vm.runInContext(source.slice(source.indexOf('function srEsc('), source.indexOf('var srMsgTimer')) +
  source.slice(source.indexOf('function renderNodes()'), source.indexOf('var speedTestPollPending')) +
  source.slice(source.indexOf('function delNode('), source.indexOf('/* ══ Subscriptions')), context);

context.SR_STATE.nodeSubscriptions = [{id: 'a', name: '机场 A'}, {id: 'b', name: '机场 B'}];
context.SR_STATE.nodes = [
  {name: 'HK 01', protocol: 'ss', subscriptions: [{id: 'a', name: '机场 A'}]},
  {name: 'JP 01', protocol: 'vless', subscriptions: [{id: 'b', name: '机场 B'}]},
  {name: 'Shared', test_id: 'shared-id', protocol: 'trojan', subscriptions: [{id: 'a', name: '机场 A'}, {id: 'b', name: '机场 B'}]},
  {name: 'Manual', protocol: 'ss', subscriptions: []},
];
element('node-search').value = '';
context.renderNodes();
const html = element('node-list').innerHTML;
assert.match(html, /机场 A/);
assert.match(html, /机场 B/);
assert.match(html, /手动添加/);
assert.equal((html.match(/Shared/g) || []).length, 2, 'shared nodes appear under each subscription');
assert.match(html, /共用/);
assert.ok(html.indexOf('机场 A') < html.indexOf('机场 B'));
assert.ok(html.indexOf('机场 B') < html.indexOf('手动添加'));
assert.equal(element('nodes-count').textContent, '4 个节点');
assert.equal((html.match(/setNode\(2\)/g) || []).length, 2, 'both rows use the original node index');
assert.doesNotMatch(html, /id="sr-lat-2"/, 'shared rows must not duplicate DOM IDs');
assert.match(html, /机场 A<span>2 个节点 · 使用中/);
context.rememberNodeGroup({isConnected: true, open: false, dataset: {group: 'b'}});
context.renderNodes();
assert.match(element('node-list').innerHTML, /data-group="b"[^>]*"\s*>/);

element('node-search').value = '机场 B';
context.renderNodes();
assert.match(element('node-list').innerHTML, /JP 01/);
assert.match(element('node-list').innerHTML, /Shared/);
assert.match(element('node-list').innerHTML, /<details [^>]* open>/);
assert.doesNotMatch(element('node-list').innerHTML, /机场 A/, 'matching a subscription does not reveal another one through shared rows');
assert.doesNotMatch(element('node-list').innerHTML, /HK 01/);
assert.doesNotMatch(element('node-list').innerHTML, /Manual/);
element('node-search').value = 'troJan';
context.renderNodes();
assert.equal(element('nodes-count').textContent, '匹配 1 / 4 个节点');
assert.equal((element('node-list').innerHTML.match(/Shared/g) || []).length, 2);
element('node-search').value = '手动';
context.renderNodes();
assert.match(element('node-list').innerHTML, /Manual/);
assert.doesNotMatch(element('node-list').innerHTML, /Shared/);
element('node-search').value = '';
context.renderNodes();
assert.match(element('node-list').innerHTML, /data-group="b"[^>]*"\s*>/, 'clearing search restores the folded group');
console.log('PASS: node list groups by subscription and searches subscription names');

element('node-dialog').showModal = () => {};
context.inspectNode(2);
assert.equal(element('detail-subscriptions').textContent, '机场 A · 机场 B');
context.inspectNode(3);
assert.equal(element('detail-subscriptions').textContent, '手动添加');
context.testNode(2);
context.testNode(2);
assert.equal(requests.length, 1, 'shared rows launch only one probe');
assert.equal((element('node-list').innerHTML.match(/>…<\/span>/g) || []).length, 2);
const [action, body, finish] = requests.shift();
assert.equal(action, 'speedtest_node');
assert.deepEqual({...body}, {index: 2, expected_id: 'shared-id'});
finish({ok: true, test_id: 'shared-id', latency: 12});
assert.equal((element('node-list').innerHTML.match(/>12ms<\/span>/g) || []).length, 2);
assert.match(element('node-list').innerHTML, /data-group="b"[^>]*"\s*>/, 'probe updates preserve folded groups');
context.confirm = msg => { assert.match(msg, /共用.*所有订阅/); return false; };
context.delNode(2);
assert.equal(requests.length, 0);
console.log('PASS: shared node details, probe state, results and delete scope');

const removed = id => ({id, name: '已移除的订阅'});
context.SR_STATE.nodes = [
  {name: 'Former 1', subscriptions: [removed('old1'), removed('old2')]},
  {name: 'Former 2', subscriptions: [removed('old2')]},
  {name: '<B>', subscriptions: [{id: 'b', name: 'B'}]},
  {name: 'Legacy'},
];
context.SR_STATE.nodeSubscriptions = [{id: 'b', name: '<New & Name>'}];
context.renderNodes();
const updated = element('node-list').innerHTML;
assert.match(updated, /&lt;New &amp; Name&gt;/);
assert.doesNotMatch(updated, /<New|<B>/);
assert.equal((updated.match(/Former 1/g) || []).length, 1);
assert.match(updated, /已移除的订阅<span>2 个节点/);
assert.match(updated, /Former 2/);
assert.match(updated, /手动添加[\s\S]*Legacy/);
assert.ok(updated.indexOf('New') < updated.indexOf('已移除的订阅'));
console.log('PASS: stale memberships, safe names and nodes without subscription metadata');
