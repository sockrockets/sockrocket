# Routing

Rule mode is the only mode that consults rules. Global sends every proxied connection to the node selected at the top of the page. Direct does not use a proxy node. A node group, and a rule pinned to one node, take effect only in rule mode.

## Matching large rule lists

Sockrocket builds prefix trees automatically when it loads or reloads rules. It looks up exact domains and domain suffixes from right to left, and IPv4 and IPv6 networks by CIDR prefix. Devices linked to the same rule group share its index. No setting or list conversion is required. Keywords, wildcard patterns, GeoIP and ports still use their existing matchers.

**The first eligible rule still wins.** Device scope and binding priority apply as before. Within a group, higher rule priority wins and ties follow configuration order. For example, if a direct rule for `example.org` and its subdomains comes before an equal-priority proxy rule for `api.example.org`, the API goes direct. To make it an exception, move the exact rule earlier or give it higher priority.

DNS groups exact names and suffixes by whether a route needs the hostname preserved. With Fake-IP enabled, a matching proxy rule can therefore preserve the name even when a direct rule overlaps it. The router chooses the exit when the client connects.

On Merlin, use **检查分流** with the client IP and destination to verify the winning rule and exit. The diagnostic trace walks rules in order so it can explain skipped entries. Its runtime can exceed the time needed to route a connection.

### Uncached domain lookup benchmark

On an ARM64 Mac, the release build matched 512 hostnames per case against 32,768 synthetic rules, half exact names and half suffixes. The table shows the median of five runs, each measuring average time per lookup.

| Result | Sequential scan | Prefix index |
|---|---:|---:|
| Match | 47.979 µs | 0.148 µs |
| No match | 87.724 µs | 0.145 µs |

These timings cover domain matching alone. They exclude index construction, DNS and network I/O. Router hardware and rule mix affect the results. To repeat the benchmark, run this command from the repository root.

```sh
cargo test -p sockrocket-core --release --lib routing_index_benchmark -- --ignored --nocapture
```

## Automatic CN preference

In Rule mode, the default China-direct policy can find a mainland CDN address without a domain rule. For an A or AAAA answer that contains only addresses outside the built-in CN ranges, Sockrocket briefly checks the configured direct DNS servers for the same name and address family. If they return a CN address, the client can use it directly. If the check times out or finds no CN address, Sockrocket keeps the primary result. This lookup also discloses the queried name to the direct DNS provider.

Exact-domain, suffix and keyword routes keep their existing DNS upstreams for matching names. Other names remain eligible for the check. In transparent mode, a Fake-IP preserves the name of a destination covered by a proxy, node, group or reject rule. This lets the router distinguish two names that share a mainland CDN address. Global proxy mode, device-specific policies and non-direct IP, GeoIP or port rules disable the extra lookup for all names.

IP-based direct rules dial an address that matched the rule. Domain-based direct rules continue to use the direct DNS group.

## Three exits

A rule exit is one of these:

| Exit | What it follows |
|------|-----------------|
| Global node (`proxy`, labeled 代理 or 全局节点) | The node selected at the top of the page, including a health auto-switch |
| One node (`node:…`, labeled 节点 · name) | That node only. Changing the top selection leaves this rule where it is |
| A node group (`group:Name`, labeled 分组 · name) | The members and strategy of that group. Switching a member does not change the global node |

Pinning one node is enough when a single rule should stay on that line. A manual group of one node does the same for every rule that names the group, so later you change the node in one place.

## Node groups

Create a group under **Nodes**. The name may contain letters (including Chinese), numbers, hyphens and underscores. There are three strategies:

- **Manual.** One node. New connections use it. Merlin saves only that node. On the desktop you can keep several members and pick which one is current; the others are not a priority list.
- **Fallback.** Several nodes, in list order. After switching to a backup, new TCP connections try it first for five minutes. Successful connections during that interval keep the original deadline. The first new connection after the deadline tries the primary again. If a member fails to establish, the rest are tried in order. New UDP associations try UDP-capable members in order until setup succeeds. An open connection is not moved.
- **URL test.** Several nodes. For five minutes, new TCP reuses the fastest recent handshake. After that the members race, and list order does not choose the winner. UDP uses that same pick.

A missing member fails closed. It is not silently replaced by the global node. Up to 64 groups, and 256 members in a fallback or URL-test group.

## Turn a group on

1. On the overview, choose **Rule**.
2. Create the group on the Nodes page.
3. On Routing rules, set that rule group's **exit** to `分组 · name`, or set one rule's action to the same group.

The rule-group exit rewrites rules that were already going through a proxy, a node, or a group. Direct and reject rules in that rule group stay as they are.

A rule group (the folder of rules on the Routing page) is not a node group. The folder organizes rules. The node group is an exit.

## Device policies in Merlin

The desktop app edits and applies global rules. When it opens a shared configuration, it preserves router-specific rules and device group bindings for use on Merlin.

The **流量去向** diagram shows device sources, shared rule groups, and exits on one canvas. Each device or subnet connects only to its own active rules, bound groups and configured fallback. Shared rules connect to **全局设备**. If a device simulation matches a subnet or shared rule, the highlighted path starts at the source that owns the match. Select a source and a group to configure their association. For an existing binding, select an exit and choose **保存此设备的绑定**. Simulations highlight the matching path on the same diagram.

Edit group contents under **规则组维护**. Move up or down to exchange positions with the adjacent rule in the same group and matching phase. Device-specific and global rules move separately, and final rules stay in the final phase. Other groups keep their positions and priorities.

Under **设备分流策略**, select a router client, a previously configured device, or a manual IP/network. The picker uses local DHCP leases and bridge neighbors. Names can be edited in the plugin. A discovered device's custom name is keyed by its MAC address, while routing uses its IP or subnet. Reserve a DHCP address if the policy should continue to apply to the same device.

Select **全局设备** for a shared binding, or select a specific device for its own binding. Named destination groups are inactive until bound. Existing configurations inherit a shared binding for each previously global group, preserving member priorities and exits. Ungrouped rules and final policies retain their original scope.

Open **添加规则组（可多选）**, select one or more groups, and apply them together. Each new group initially uses its own rule actions. The per-device binding priority (0–65535, default 0) applies to all groups selected in that batch. Higher values match first among applicable bindings. Ties use member rule priority, then configuration order. For the same member at equal binding priority, a narrower source wins. Select a group under **使用的规则组** to change its priority and exit for this device or remove its link independently. The link follows the group's enabled, global destination rules as you edit them. Assigned devices check their own destination rules and linked groups, then domestic direct routing and their own fallback (proxy by default). Other devices use the global rules, domestic direct routing and **全局兜底**. Changing a device name does not restart the proxy.

A new AI preset group starts enabled. Bind it to **全局设备** or to the intended device or subnet. Importing the preset again adds only missing rules. If the group was entirely disabled, its new rules also stay disabled. Choose **沿用组内各条规则的出口** to keep the nodes, direct routes and rejections configured on individual members. A specific binding exit overrides every matching member for that source. The group summary shows its bindings. In **检查分流**, enter the client address and a hostname such as `chatgpt.com` to see which binding and exit won.

## Import a rule list into a Merlin rule group

Select a named rule group and choose **添加规则 → 从链接导入**. Paste a trusted HTTP(S) link to a UTF-8 list or a Mihomo domain or IP MRS file. Choose the exit and [update mode](#update-remote-rules), then select **读取并预览**. Review the normalized lines and skipped counts before you confirm. To paste a Clash YAML document instead, use the bulk editor and select **预览规则**. The router receives the pasted text, so prefer copying just the rules section.

The importer reads a provider's `payload`, the top-level `rules` in a profile, or a YAML list. Other profile settings and proxies are excluded from the preview and saved rules. For example:

```yaml
payload:
  - 'api.example.org'
  - '+.example.net'
  - '*.video.example.org'
  - '.media.example.org'
```

| Provider entry | Hosts matched |
|---|---|
| `api.example.org` | Only this host |
| `+.example.net` | The domain and all subdomains |
| `*.video.example.org` | Exactly one additional label |
| `.media.example.org` | One or more additional labels |

Sockrocket uses `DOMAIN-PATTERN` in the editor and exports to preserve label matching. In a `DOMAIN-WILDCARD` rule, `*` matches any sequence of characters, including dots, and `?` matches one character. An unmarked plain text list of bare names retains the legacy suffix default. Use `DOMAIN,api.example.org` for an explicit exact match.

- The selected exit applies when the action is missing or names a foreign policy. `DIRECT`, `PROXY`, `REJECT` and valid local `node:` or `group:` references keep their meaning. `REJECT-DROP` uses Sockrocket's reject action.
- IP rules include IPv4, IPv6, `IP-CIDR6` and `GEOIP,PRIVATE`. The parser accepts `no-resolve` on IP rules. DNS resolution follows Sockrocket's existing policy. A port list such as `DST-PORT,80/443/8000-8010,DIRECT` becomes three rules.
- Previews of links, pasted YAML and uppercase Clash CSV lists count skipped selectors such as `GEOSITE`, `RULE-SET`, `PROCESS-NAME`, logical expressions, source modifiers and `MATCH`. Configure device bindings and fallback exits separately. A malformed rule or a list with no usable rules stops the import. Replacing a whole group also stops if the preview would skip any entry. Group edits and native CSV with SOURCE or rule names use strict validation.

Each rule group keeps its own copy of a rule. Within a group, a duplicate has the same client source, match type and pattern. An exact domain and a domain suffix are distinct, even inside an MRS set. Bulk paste skips existing matches by default. Choosing **替换** updates only matching members in that group. Pasting an unchanged batch skips the save and reload. When saving a whole group with overlapping entries, enabled rules take precedence over disabled ones. Higher priority wins, with the first entry winning ties. Non-overlapping members of a domain set stay in the group.

Saving a group preserves the order of unchanged rules relative to other groups. If the configuration lists A, B, A, saving A keeps the second A rule after B. The desktop and Merlin editors also preserve each matching rule’s enabled state and priority unless you explicitly change them.

Link imports append to the selected group, ignoring remote group directives and skipping duplicates. Bind the group to the intended devices to activate it. Text and expanded previews are limited to 2 MiB and 32,768 rules. Large MRS files can pack multiple domains into one rule. The download timeout is 30 seconds. Update the Merlin plugin's backend and WebUI together.

### Update remote rules

By default, Merlin saves the link when you confirm the import. While the service is enabled, the router checks it daily at **04:30 local time**. Under **更新方式**, choose **保留链接，仅手动更新** to save the link without scheduling updates, or **仅导入一次，不保存链接** for a one-time copy. Editing the preview makes the import a one-time copy. Read the link again to save it.

Open **本组远程规则** to refresh one link with **立即更新**, turn daily updates on or off, or view the URL. A successful refresh replaces only that link's rules in this group, removing entries dropped by the provider. Manual rules and other links' rules stay in place. A failed refresh leaves the previous rules intact. **解除关联** removes the link and keeps its rules as local entries.

Older versions did not save links. Reimporting a URL skips existing rules, which stay local. To keep the entire list in sync, import it into a new group and bind your devices to that group. The router stores the full URL in its configuration. Redact any access tokens before sharing a configuration file or screenshot.

## Example

```text
DOMAIN-SUFFIX,example.com,group:Video
SOURCE,192.0.2.10/32,MATCH,group:Work
```

`Video` and `Work` must already exist. These addresses are examples only.
