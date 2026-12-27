# Concord Android CLI（非官方 ARM64 独立构建）

以 Concord 7305c410 为基线的独立 CLI，移植了 FlClash-Smart v0.9.7.3 的 Smart 选路功能，不是 APK 或 libconcord.so。目标：Android 7.0+（API 24）arm64-v8a。使用 Android 系统动态链接器；不需要 FlClash。版本命令沿用上游 0.1.1，具体源码见 SOURCE_COMMIT。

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

本构建不提供 Android VPNService、自动路由、Tailscale 配套库或 boxproxy 的替换脚本。不要把它改名覆盖 mihomo；参数、生命周期及平台权限不同。`-t` 是配置检查，不能证明运行成功。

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
