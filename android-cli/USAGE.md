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

## 通用 Android Root CLI（外部脚本管路由）

发行包基于 SOURCE_COMMIT 指定的源码构建，已集成 Root TUN，版本标识以 -root 结尾。

BoxProxy：只用空闲的 `meow` 槽，关闭同槽其他更新源，普通版和 Smart 二选一。选 GitHub Release 最新稳定版，正则 `^concord-smart-android-arm64[.]zip$`，包内路径 `concord`。先用 Redirect 验证启动，勿覆盖其他内核。Root TUN 仍需另行配置外部路由。
嵌入模式仍由宿主提供 VPN 文件描述符。无需 BoxProxy，普通 Shell 或现有管理器都可以启动；不需要授予新 APK 权限。

预检 `./concord -t -d ./home -f ./profile.yaml`，启动去掉 `-t`。两个参数支持相对或绝对路径，顺序可交换。源文件由调用者维护，工作副本和缓存写到给定目录下的 `concord-state/`。仅用可信配置，在权限受控的目录运行。

仅创建网卡的配置示例（合并到自己的配置；不要重复添加 tun 段）：

```yaml
tun:
  enable: true
  device: concord0
  mtu: 1500
  auto-route: false
  auto-redirect: false
  auto-detect-interface: false
  dns-hijack: ["any:53"]
```

- `-t` 只检查配置，不打开网卡，不证明有设备权限。启用 TUN 需要 Android 内核支持、可访问的 TUN 设备和网络管理权限；SELinux 仍可能拒绝。打开或配置失败应报错退出，不降级成直连。
- `device` 省略时为 `concord0`，显式名称最多 15 个 ASCII 字符，只用字母、数字、点、短线、下划线，不可占用现有接口。MTU 默认 1500。沿用 Concord 原生 Rust 栈；来自其他内核的 `stack: lwip` 不会切换实现。IPv4 取 dns.fake-ip-range 的首地址 /30；顶层 ipv6 启用时同时使用内核内置的 IPv6 地址。
- 只做外部路由模式，不修改全局防火墙、策略路由和系统 DNS。必须明确 `auto-route: false`；不要启用 auto-redirect 或 strict-route。启动前先规划核心自身流量排除与防回环；确认进程仍存活、接口和地址就绪后才由自己的启动器应用规则。仅看到网卡不等于流量已接管。
- 先在测试环境对照 TCP、UDP、DNS 和 IPv6，再接管实际流量。SIGHUP 可以重读规则，在线改 TUN 参数、开关、地址或关联的 IPv6 设置会在提交前被拒绝；重建网卡前先撤销外部规则并停旧进程。SIGTERM 正常退出关闭非持久网卡；外部规则仍由创建者负责回收。
- 不启用 TUN 时仍可使用原有 Redirect 模式。不要假定所有管理器的默认 TUN 模式都会接管路由，先核对最终传入的配置。若目标槽位已有 Meow 或 Mihomo，勿覆盖，改用独立目录。保留原程序及配置可回退。
- 若设备已被其他 VPN 或管理器接管，不要让两个管理器同时改路由。Root 真机上的实际接管与退出后清理必须单独验证。

Android 会过滤低于 1024 的监听端口，管理模式遇到此类配置、空文件或无效配置时会报错。请使用高端口，例如 DNS 1053。不附带 Tailscale 配套库。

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
