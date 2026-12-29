# Concord Android CLI（非官方 ARM64 独立构建）

Smart 版在上游 Concord 内核上加入了 FlClash-Smart 的 Smart 选路功能（来源提交见 SMART-NOTICES.txt）。适用于 Android 7.0+（API 24）ARM64，不是 APK 或 libconcord.so，不需要 FlClash。版本输出含构建类型和源码提交前 12 位，完整提交见 SOURCE_COMMIT。

在电脑上核对 SHA256SUMS，将文件放进安卓 shell 有权执行且仅自己使用的新目录。不要从共享存储直接执行。以下是设备端的示例，在该目录中运行：

```sh
chmod 700 concord
export TMPDIR="$PWD"
./concord --version
./concord -t -c "$PWD/example.yaml"
# 在 Android 目标平台解析该配置：
./concord -t --android -c "$PWD/example.yaml"
./concord run -d "$PWD/home" -c "$PWD/example.yaml"
```

示例仅提供 127.0.0.1:29871 上的 HTTP / SOCKS5 直连代理，无远程节点，无认证，不接管系统流量。仅用于可信测试设备。请避免占用已有端口。前台 Ctrl+C 停止。工作目录须独立，内核会维护其中的配置副本。

## Android ARM64：独立 Root 模式与外管模式

版本标识含 `-bare-root`。SOURCE_COMMIT 是包含独立路由实现的完整源码提交。仅在可恢复、已授权的 Root 测试设备上使用。先关闭其他 VPN、BoxProxy 和流量接管服务，保留 USB 连接，不要依赖网络远程操作。不要覆盖其他核心。

在全新、非共享、仅自己可访问的可执行目录中放置 `concord` 和自己的 `profile.yaml`，并以 Root 执行：

```sh
chmod 700 ./concord
export TMPDIR="$PWD"
./concord -t -d ./state -f ./profile.yaml
./concord -d ./state -f ./profile.yaml
```

将下列字段合并到自己的配置；不要重复定义 tun。example.yaml 仅为本地直连演示，不是代理节点配置。

```yaml
ipv6: true
tun:
  enable: true
  device: concord0
  mtu: 1500
  auto-route: true
  auto-detect-interface: true
  auto-redirect: false
  strict-route: true
  disable-icmp-forwarding: true
  dns-hijack: ["any:53", "tcp://any:53"]
```

- `auto-route` 和 `strict-route` 同时为 true 时启用裸核心；请显式写出（解析器默认 auto-route 为 true）。auto-detect-interface 需开启：每个新出站由 Android netd 选择当前网络，不绑定固定物理网卡；监听地址与默认路由事件，重置上游会话。auto-redirect 不支持。
- 仅负责本机，不代理热点转发。不支持局部路由、UID、端口或接口过滤。保留 local 表；以 Netlink 下发独立表 20226 和本机优先级 8990、8991，后者是不可达兜底。核心出站保留 0x01000000 位绕过该表；不要与其他打标程序共用。顶层 ipv6 为 false 时普通本机 IPv6 出站也会被拦截，避免漏走。此机制不替代系统防火墙，不能保证所有厂商 ROM、其他规则或强制绑定网络的应用不泄漏。
- 外部管理器模式：把 auto-route、strict-route、auto-redirect、auto-detect-interface 都设为 false；只创建 TUN，外部管理器负责路由和回收。嵌入式 VPN 描述符路径保持不变。不要叠加接管脚本。
- 仅预检不打开设备。实际启动还需要 /dev/tun、网络管理权限、SO_MARK、Netlink 路由及通知权限；SELinux 可拒绝。使用可用远程节点及相应 DNS 配置，端口 ≥1024。53 劫持不等同于处理私人 DNS 或所有加密 DNS。
- 正常停止用前台 Ctrl+C 或向本次进程发 SIGTERM；不要强杀。重载不允许改变 TUN、MTU、IPv6 或网段，需先停止再重启。
- 强杀、掉电或系统拒绝回收时不能保证清理。预先在设备上记录 `ip -4 rule`、`ip -6 rule`、`ip -4 route show table 20226`、`ip -6 route show table 20226`；停机后比对。若遗留不可达规则，可能断网；不要清空系统规则，优先通过 USB 检查并重启测试机恢复。
- 异常退出且已确认核心停止后，可在相同权限下执行 `./concord --recover-android-routes`。它先获取独占锁，拒绝非空表或冲突，只移除完整匹配本模式（含协议号 202）的遗留策略规则。旧内核若不保留协议号或遇到其他冲突，会拒绝删除；请重启恢复。不是常驻看门狗。
- 需要验证冷启动、DNS/IPv4/IPv6、断网、切网和退出清理后再考虑日常使用。

## 启用 Smart

示例保持普通直连。要启用 Smart，在自己的配置副本中只把目标自动组的 `type: url-test` 改成 `type: smart`，保留组名、`proxies` 或 `use`、过滤条件和分流引用。不要改手选或故障转移组。未使用 Smart 的配置不启用学习器。

```yaml
proxy-groups:
  - name: Auto
    type: smart
    proxies: [East, West]  # 替换成已有节点
    uselightgbm: false
    prefer-asn: false
    collectdata: false
```

传统评分无需模型。模型和 ASN 数据库不随 CLI 分发。启用 `uselightgbm` 后可在 `-d` 目录提供可信的 `Model.bin`；缺失或损坏时可能联网获取，即使没开定时更新。模型不可用时使用传统评分。`prefer-asn` 可能增加 DNS 查询，使用 ASN 数据库。使用 Smart 时可能查询公网出口信息或通过候选线路对目标站点作连通性检查。学习文件 `smart-*.json` 可能含有域名、IP、规则和节点名。训练采集另行开启才写入 `smart_weight_data.csv`。请保护工作目录，勿将这些文件公开。
