// Group the Merlin node list by subscription using synthetic catalog data only.
const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict');
const source = fs.readFileSync('merlin/webui/sockrocket.asp', 'utf8');
const elements = {};
const element = id => elements[id] ||= {value: '', textContent: '', innerHTML: ''};
const context = vm.createContext({
  srElement: element,
  srEsc: v => String(v ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c])),
  latClass: () => '',
  latText: () => '12 ms',
  nodeLoadError: '',
  nodeSwitchPending: false,
  SR_STATE: {page: 'nodes', status: {active_node: 0}, lat: {}, nodes: [], nodeSubscriptions: []},
});
vm.runInContext(source.slice(source.indexOf('function renderNodes()'), source.indexOf('var nodeSwitchPending')), context);

context.SR_STATE.nodeSubscriptions = [{id: 'a', name: '机场 A'}, {id: 'b', name: '机场 B'}];
context.SR_STATE.nodes = [
  {name: 'HK 01', protocol: 'ss', subscriptions: [{id: 'a', name: '机场 A'}]},
  {name: 'JP 01', protocol: 'vless', subscriptions: [{id: 'b', name: '机场 B'}]},
  {name: 'Shared', protocol: 'trojan', subscriptions: [{id: 'a', name: '机场 A'}, {id: 'b', name: '机场 B'}]},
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

element('node-search').value = '机场 B';
context.renderNodes();
assert.match(element('node-list').innerHTML, /JP 01/);
assert.match(element('node-list').innerHTML, /Shared/);
assert.doesNotMatch(element('node-list').innerHTML, /HK 01/);
assert.doesNotMatch(element('node-list').innerHTML, /Manual/);
console.log('PASS: node list groups by subscription and searches subscription names');
