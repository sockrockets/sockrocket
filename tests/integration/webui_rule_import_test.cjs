// Link and pasted Clash previews are read-only until the user confirms.
const fs=require('node:fs'),vm=require('node:vm'),assert=require('node:assert/strict');
const source=fs.readFileSync('merlin/webui/sockrocket.asp','utf8');
const elements={},requests=[],messages=[];let discard=true;
const element=id=>elements[id]||={value:'',checked:true,hidden:false,disabled:false,style:{},parentElement:{style:{}},innerHTML:'',textContent:'',focus(){},scrollIntoView(){},setAttribute(){},showModal(){this.open=true;},close(){this.open=false;}};
const c=vm.createContext({URL,confirm:()=>discard,SR_PROXY_GROUPS:[{name:'Japan'}],srElement:element,srApi:(...r)=>requests.push(r),srEsc:v=>String(v??''),srShowMsg:m=>messages.push(m),toastResp(){},setProxyGroupTargets(){},renderDevicePolicies(){},SR_STATE:{status:{running:false,proxy_mode:'rule'},ruleRows:[{index:0,source:'',group:'Emby',rule_type:'domain',pattern:'existing.invalid',target:'group:Japan',enabled:false,priority:3},{index:1,source:'',group:'Other',rule_type:'geoip',pattern:'CN',target:'direct',enabled:true,priority:0}]}});
vm.runInContext(source.slice(source.indexOf('var RULE_TYPE_LABEL'),source.indexOf('var ruleExportPending')),c);c.RULE_RULE_REVISION='revision';c.RULE_TARGET_LABEL['group:Japan']='Japan';c.renderRules();
const request=action=>{const i=requests.findIndex(r=>r[0]===action);assert.ok(i>=0,action);return requests.splice(i,1)[0];};
c.startRuleImport();assert.equal(c.RULE_WORKSPACE_MODE,'import');assert.equal(c.RULE_EDIT_GROUP,null);assert.equal(element('rule-target').value,'group:Japan');
assert.equal(element('rule-batch').value,'');assert.match(element('rule-batch').placeholder,/读取链接后/);
assert.equal(element('rule-import-panel').hidden,false);assert.equal(element('rule-list-panel').hidden,true);
for(const url of ['file:///etc/passwd','https://','https://user:secret@example.invalid/list']){element('rule-import-url').value=url;c.fetchRuleList();assert.equal(requests.length,0);}
element('rule-import-url').value='https://example.invalid/rules.list';c.fetchRuleList();let read=request('fetch_rule_list');
assert.equal(read[1].target,'group:Japan');assert.equal(read[1].group,'Emby');assert.equal(c.rulePending,false,'read does not start a mutation');
c.fetchRuleList();assert.equal(requests.length,0,'duplicate fetch is disabled');
read[2]({ok:true,count:2,skipped:{'IP-ASN':5,'PROCESS-NAME':5},text:'DOMAIN,new.invalid,group:Japan\nGEOIP,CN,DIRECT'});
assert.match(element('rule-import-state').textContent,/IP-ASN × 5、PROCESS-NAME × 5/);
assert.match(element('rule-preview-summary').textContent,/IP-ASN × 5、PROCESS-NAME × 5/);
assert.match(element('rule-preview-summary').textContent,/跳过组内已有规则.*其他组的相同规则会保留/);
assert.equal(requests.length,0,'successful fetch must not apply');assert.equal(c.ruleWorkspaceDirty(),true);
assert.match(element('rule-batch').value,/group:Japan/);c.previewRuleChanges();assert.equal(requests.length,0);
element('rule-dup').value='replace';c.previewRuleChanges();c.applyRulePreview();let add=request('batch_add_rules');
assert.equal(add[1].replace,false,'link imports cannot overwrite other rules');assert.equal(add[1].group_only,true);assert.equal(add[1].group,'Emby');
assert.ok(!requests.some(r=>r[0]==='replace_rule_group'),'import must never replace the whole group');
add[2]({ok:true});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v2'});assert.equal(c.RULE_WORKSPACE_MODE,'list');
// Slow responses cannot overwrite edits or write into a different group.
c.startRuleImport();element('rule-import-url').value='https://example.invalid/list';c.fetchRuleList();read=request('fetch_rule_list');
element('rule-target').value='direct';read[2]({ok:true,count:1,text:'DOMAIN,wrong.invalid,PROXY'});assert.equal(element('rule-batch').value,'');assert.match(element('rule-import-state').textContent,/未覆盖草稿/);
c.fetchRuleList();read=request('fetch_rule_list');element('rule-batch').value='DOMAIN,draft.invalid,DIRECT';read[2]({ok:true,count:1,text:'DOMAIN,late.invalid,PROXY'});assert.match(element('rule-batch').value,/draft.invalid/);
c.fetchRuleList();read=request('fetch_rule_list');c.changeRuleGroup('Other');c.startRuleImport();element('rule-import-url').value='https://example.invalid/new-list';c.fetchRuleList();let newest=request('fetch_rule_list');
read[2]({ok:true,count:1,text:'DOMAIN,stale.invalid,PROXY'});assert.equal(c.RULE_IMPORT_PENDING,true,'stale response cannot finish the new request');assert.equal(element('rule-batch').value,'');
newest[3]({ok:false,msg:'链接返回 HTTP 404'});assert.equal(c.RULE_IMPORT_PENDING,false);assert.match(element('rule-import-state').textContent,/404/);assert.equal(c.RULE_SELECTED_GROUP,'Other');
element('rule-batch').value='DOMAIN,keep.invalid,DIRECT';discard=false;c.fetchRuleList();assert.equal(requests.length,0,'reread protects the preview');c.changeRuleGroup('Emby');assert.equal(c.RULE_SELECTED_GROUP,'Other');
discard=true;c.fetchRuleList();read=request('fetch_rule_list');read[3]({error_code:'timeout'});assert.match(element('rule-batch').value,/keep.invalid/);assert.equal(element('rule-import-fetch').disabled,false);
c.openRuleGroupCreator('url');
element('rule-new-group-name').value='Other';c.createRuleGroup();
assert.equal(c.RULE_SELECTED_GROUP,'Other');assert.equal(element('rule-batch').value,'DOMAIN,keep.invalid,DIRECT');
element('rule-new-group-name').value='New from URL';c.createRuleGroup();
assert.equal(c.RULE_WORKSPACE_MODE,'import');assert.equal(requests.length,0);
element('rule-import-url').value='https://example.invalid/list';c.fetchRuleList();read=request('fetch_rule_list');
assert.equal(read[1].group,'New from URL');
read[2]({ok:true,count:1,text:'DOMAIN,one.invalid,PROXY'});
c.previewRuleChanges();assert.equal(requests.length,0);c.applyRulePreview();add=request('batch_add_rules');
assert.equal(add[1].group,'New from URL');assert.equal(add[1].replace,false);
assert.equal(requests.length,0);console.log('PASS: group/node-group import routing, explicit confirmation, append-only requests, validation, stale responses, failures and draft protection');

// An unchanged cached preview sends only its reference. A failed lookup keeps the editor usable.
add[2]({ok:true});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v3'});
function fetchCachedPreview(text) {
  c.startRuleImport();element('rule-import-url').value='https://example.invalid/large.list';
  c.fetchRuleList();
  const read=request('fetch_rule_list');
  assert.equal(read[1].cache_preview,true);
  read[2]({ok:true,text,count:1800,preview_token:'a'.repeat(96)});
}
const largeText='DOMAIN,cache.example.invalid,DIRECT\n'.repeat(1900);
fetchCachedPreview(largeText);
c.applyRulePreview();add=request('batch_add_rules');
assert.equal(add[1].preview_token,'a'.repeat(96));
assert.equal(Object.hasOwn(add[1],'text'),false);
assert.ok(JSON.stringify(add[1]).length<512);
add[2]({ok:false,preview_unavailable:true,msg:'临时预览已过期，草稿已保留。'});
request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v4'});
assert.match(element('rule-import-state').textContent,/已过期/);
assert.equal(element('rule-batch').value,largeText);
c.previewRuleChanges();c.applyRulePreview();add=request('batch_add_rules');
assert.equal(add[1].text,largeText);
assert.equal(Object.hasOwn(add[1],'preview_token'),false);
add[2]({ok:true});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v5'});
fetchCachedPreview(largeText);
element('rule-batch').value='DOMAIN,edited.invalid,DIRECT';
c.previewRuleChanges();c.applyRulePreview();add=request('batch_add_rules');
assert.equal(add[1].text,'DOMAIN,edited.invalid,DIRECT');
assert.equal(Object.hasOwn(add[1],'preview_token'),false);
console.log('PASS: unchanged preview reuses token, edited and expired previews submit the retained draft');

add[2]({ok:true});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v6'});
c.startRuleImport();
element('rule-import-url').value='https://example.invalid/cn.mrs';
c.fetchRuleList();
const packed='DOMAIN-SET,+.first.example|second.example|+.third.example,DIRECT';
request('fetch_rule_list')[2]({ok:true,text:packed,count:1,packed_domains:3,preview_token:'b'.repeat(96)});
assert.match(element('rule-import-state').textContent,/3 个域名/);
assert.equal(element('rule-batch').value,packed);
assert.match(element('rule-preview-text').textContent,/域名集合（3 个域名）.*DIRECT/);
c.applyRulePreview();add=request('batch_add_rules');assert.equal(add[1].preview_token,'b'.repeat(96));
add[2]({ok:true});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v7'});

// Only the extracted rules should be shown and sent back when confirming a profile.
const yaml='proxies:\n  - name: Private\n    password: never-echo-this\nrules:\n  - GEOIP,PRIVATE,DIRECT\n  - DOMAIN-WILDCARD,api-?.*.example.org,Japan\n  - MATCH,PROXY';
const normalized='GEOIP,PRIVATE,DIRECT\nDOMAIN-WILDCARD,api-?.*.example.org,group:Japan';
const parsed={ok:true,count:2,skipped:{MATCH:1},text:normalized};
c.changeRuleGroup('Emby');c.startRuleAddition();
c.RULE_TARGET_LABEL['group:Japan']='Japan';element('rule-target').value='group:Japan';
element('rule-entry-mode').value='bulk';
element('rule-batch').value=yaml;
element('rule-priority').value='7';
element('rule-source').value='192.0.2.4';
c.previewRuleChanges();read=request('preview_rule_list');
assert.equal(read[1].text,yaml);
assert.equal(read[1].cache_preview,false,'device-scoped paste must keep the selected source');
assert.equal(read[1].target,'group:Japan');
assert.equal(read[1].group,'Emby');
assert.equal(c.rulePending,false);
assert.equal(element('rule-bulk-preview').disabled,true);
read[5](52);assert.match(element('rule-bulk-preview').textContent,/52%/);
c.previewRuleChanges();assert.equal(requests.length,0,'no duplicate preview');
read[2](parsed);
assert.equal(element('rule-bulk-preview').disabled,false);
assert.equal(element('rule-preview-dialog').open,true);
assert.equal(element('rule-preview-text').textContent,normalized);
assert.match(element('rule-preview-summary').textContent,/MATCH × 1/);
assert.doesNotMatch(element('rule-preview-summary').textContent,/never-echo-this|proxies/);
assert.equal(element('rule-batch').value,yaml);
assert.equal(requests.length,0,'preview must not write');
element('rule-priority').value='8';c.applyRulePreview();
assert.equal(requests.length,0,'post-preview edits require a fresh preview');
c.previewRuleChanges();request('preview_rule_list')[2](parsed);c.applyRulePreview();
add=request('batch_add_rules');
assert.equal(add[1].text,normalized);
assert.doesNotMatch(JSON.stringify(add[1]),/never-echo-this|proxies/);
assert.equal(add[1].group,'Emby');assert.equal(add[1].target,'group:Japan');
assert.equal(add[1].priority,8);assert.equal(add[1].source,'192.0.2.4');
add[2]({ok:false,msg:'retry'});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v8'});
assert.equal(element('rule-batch').value,yaml,'failed confirmation retains the original draft');

// A large normalized list can reuse the same private token as link previews,
// but only if the user's requested changes are append-only in a named group.
element('rule-source').value='';element('rule-dup').value='replace';
c.previewRuleChanges();read=request('preview_rule_list');
assert.equal(read[1].cache_preview,false);
read[2]({...parsed,preview_token:'c'.repeat(96)});
assert.match(element('rule-preview-summary').textContent,/仅替换组内有变化的规则.*其他组的相同规则会保留/);
c.applyRulePreview();add=request('batch_add_rules');
assert.equal(add[1].text,normalized);assert.equal(add[1].replace,true);assert.equal(add[1].group_only,false);
add[2]({ok:false,msg:'retry'});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v8'});
element('rule-dup').value='skip';c.previewRuleChanges();read=request('preview_rule_list');
assert.equal(read[1].cache_preview,true);
read[2]({...parsed,preview_token:'d'.repeat(96)});c.applyRulePreview();add=request('batch_add_rules');
assert.equal(add[1].preview_token,'d'.repeat(96));assert.equal(add[1].group_only,true);
assert.equal(add[1].replace,false);assert.equal(add[1].priority,8);
assert.equal(Object.hasOwn(add[1],'text'),false);
assert.doesNotMatch(JSON.stringify(add[1]),/never-echo-this|proxies/);
add[2]({ok:false,preview_unavailable:true,msg:'预览过期'});request('get_rules')[2]({ok:true,rules:c.SR_STATE.ruleRows,revision:'v8'});
assert.equal(element('rule-batch').value,yaml);

// A slow response must not approve newer edits, including switching to a different group.
c.previewRuleChanges();read=request('preview_rule_list');element('rule-target').value='direct';read[2](parsed);
assert.equal(element('rule-preview-dialog').open,false);
assert.match(messages.at(-1),/重新预览/);
c.previewRuleChanges();read=request('preview_rule_list');c.changeRuleGroup('Other');read[2](parsed);
assert.equal(element('rule-preview-dialog').open,false);assert.equal(element('rule-batch').value,'');
assert.equal(c.RULE_SELECTED_GROUP,'Other');
c.startRuleAddition();element('rule-entry-mode').value='bulk';
for(const document of ["\uFEFF# comment\npayload:\n  - '+.example.com'","# comment\n- example.com", "['example.com']", '{"rules":["DOMAIN,example.com,DIRECT"]}',"---\nrules: []"]){
  element('rule-batch').value=document;c.previewRuleChanges();read=request('preview_rule_list');
  assert.equal(read[1].text,document);read[3]({ok:false,msg:'无法解析'});
  assert.equal(element('rule-preview-dialog').open,false);
  assert.equal(element('rule-batch').value,document);
}
element('rule-batch').value='proxies:\n  - password: never-echo-this';
c.previewRuleChanges();assert.equal(element('rule-preview-dialog').open,false);
assert.doesNotMatch(messages.at(-1),/never-echo-this/);
assert.equal(requests.length,0);
// A classical .list can also mix destination and unsupported rules.
element('rule-batch').value='# mixed\nDOMAIN,example.org,PROXY\nGEOSITE,CN,DIRECT';
c.previewRuleChanges();read=request('preview_rule_list');
read[2]({ok:true,text:'DOMAIN,example.org,PROXY',count:1,skipped:{GEOSITE:1}});
assert.match(element('rule-preview-summary').textContent,/GEOSITE × 1/);
assert.equal(element('rule-preview-text').textContent,'DOMAIN,example.org,PROXY');
assert.equal(requests.length,0);
element('rule-preview-dialog').close();
for(const native of ['# @group Test\nDOMAIN,x.test,PROXY','DOMAIN,x.test,PROXY # title','CN,JP,US','aa.test,bb.test']){
  assert.equal(c.isPastedClashList(native),false,native);
}
const csv='# rules: not YAML\n# - payload:\nSOURCE,192.0.2.1,DST-PORT,80/443/8000-8002,DIRECT';
element('rule-batch').value=csv;c.previewRuleChanges();
assert.equal(requests.length,0);assert.equal(element('rule-preview-text').textContent,csv);
element('rule-preview-dialog').close();c.cancelRuleEditor();

// A partial YAML preview must never delete omitted group members.
c.changeRuleGroup('Emby');c.changeRuleWorkspaceMode('bulk');
element('rule-batch').value=yaml;c.previewRuleChanges();request('preview_rule_list')[2](parsed);
assert.equal(element('rule-preview-dialog').open,false);
assert.match(messages.at(-1),/整组替换.*MATCH × 1/);
assert.equal(element('rule-batch').value,yaml);assert.equal(requests.length,0);
element('rule-batch').value=yaml.split('\n  - MATCH')[0];c.previewRuleChanges();
read=request('preview_rule_list');assert.equal(read[1].cache_preview,false);
read[2]({...parsed,skipped:{}});c.applyRulePreview();
const replace=request('replace_rule_group');
assert.equal(replace[1].text,normalized);
assert.doesNotMatch(JSON.stringify(replace[1]),/never-echo-this|proxies/);
assert.equal(replace[1].group,'Emby');assert.equal(replace[1].revision,'v8');
console.log('PASS: Clash YAML redaction, skipped counts, explicit confirmation, source and draft protection, strict replacement');
