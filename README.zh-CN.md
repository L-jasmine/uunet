# uunet

[English](README.md)

一个基于 UU 远程协议的终端 UI(TUI)工具:用你自己的 UU 账号登录,查看名下设备,在你自己的多台机器之间建立**双向 TCP 端口映射**——不需要桌面客户端。

> ⚠️ **免责声明** —— uunet 是基于逆向工程协议知识的非官方第三方客户端,与网易无隶属、认可或认证关系。你必须使用自己的账号,并且只连接你有权控制的设备。使用网易服务须遵守官方服务条款:
> https://adl.netease.com/d/g/uuremote/c/licenseandservice?type=pc&direct=1
>
> 📮 **侵权联系删除** —— 如本仓库任何内容侵犯了你的权利,请到
> https://github.com/L-jasmine/uunet/issues 提 issue(或联系仓库所有者),
> 经核实后会立即删除相关内容。
>
> 📢 **对官方产品的期望** —— 强烈希望网易为 **Android 客户端加入端口映射功能**,并推出**官方 Linux 客户端**。

## 功能

- **登录** —— 手机端扫码,或从本地 token 文件恢复会话(未过期免扫码)
- **设备列表** —— 名下机器与在线状态
- **主控方向** —— 把*其他节点*的 TCP 端口映射到本机:加入目标房间、协商 WebRTC、通过认证数据通道转发本地连接
- **被控方向** —— 把*本机*端口暴露给*其他节点*:在线登记、接受端口映射会话、按你配置的拨号白名单逐连接外呼
- **受限环境韧性** —— netlink/getifaddrs 被沙箱或安全策略禁用时,ICE 回退到默认路由接口,STUN/中继路径照常可用

## 构建

Linux x86_64(以 Arch 系发行版为主):

```bash
git clone https://github.com/L-jasmine/uunet.git
cd uunet
cargo build --release
```

除 Rust 工具链外无需额外系统包;WebRTC/KCP 协议栈在 `vendor/` 目录内,通过 `[patch.crates-io]` 接入。

## 使用

```bash
./target/release/uunet          # 启动 TUI
./target/release/uunet --host   # 登录后同时启用被控(端口映射)服务
```

各页面底部有键位说明:

- **登录** —— 手机端扫码
- **设备** —— `Enter` 进入选中设备的映射页,`h` 进入被控白名单页
- **映射页** —— `a` 加规则、`空格` 启停、`c` 按本设备偏好连接/断开会话、`r` 网络控制、`d` 删除
- **被控页** —— 管理拨号白名单(本机允许被要求连接的目标)

### 可选的屏幕采集实验

以下两种模式会在已验证的帧率和画质权益范围内尝试 `CaptureSetting` 自动画质协商，不修改物理分辨率或 DPI。STREAMER 通道打开后每 30 秒检查一次，仅当采集期间有新的可识别视频主流包时发送 `connection_period_stats_event`。报告包含轨道、累计包数和按序号窗口估计的丢包数，解码和显示帧数为零。状态栏上报次数仅表示本地发送成功，不代表远端确认。20 秒模式通常不会触发上报。

`./target/release/uunet --screen-keepalive` 持续请求接收真实屏幕流，不弹窗、不解码、不保存。没有 20 秒限制，断开对应映射会话或正常退出时请求停采。仅用于已获授权的设备，自动重连不重复开启。与下方限时模式二选一。

`./target/release/uunet --screen-warmup` 仅用于你有权采集屏幕的设备。此选项会在每次手动建连时尝试**真实的屏幕采集**，不是关闭显示器电源，也不会绕过远端权限或隐藏系统提示。自动重连不重复启动采集。

收到目标屏幕信息、采集能力和视频轨道注册确认后，主控请求单屏采集，再在同一会话启动端口映射。音视频只接收丢弃，不解码、不展示、不保存。20 秒从发起采集请求开始计算，到期请求停采；无法发送停止请求或宽限期后仍有视频时关闭会话。没有可用屏幕、协商超时或被拒绝则跳过预热。该实验额外消耗带宽，不保证提高速度。普通启动不启用此功能。

### 对照测试跨境线路

主控对已知兼容的设备（平台 1 ≥ 4.47.0、macOS ≥ 4.46.0）在 PB 握手后通过 TEXT 发送已验签的权益快照。按 `r` 查看远端确认状态。初次等待最多 2 秒，未确认时后台重试，不阻塞映射。会话中定期重新查询、验签并同步（正常最多间隔 5 分钟，临近过期提前刷新），不是服务端实时推送。确认仅表示对端接受此次同步，不表示线路已提速。

连接时查询账号会员类型及签名权益表。`c` 使用本设备上次成功选择的策略，新设备默认智能选路。智能模式先按服务端策略连接；仅当房间明确为跨境、实际使用中转、跨境及中转权益均有效、服务端未禁用自动切换且提供 TURNS 时，才尝试一次 TLS 重协商。境内和直连不主动切换。若无法验证权益，仍可尝试服务端默认连接，但不会发送未验证的权益。按 `r` 打开网络控制，↑/↓ 选择策略，Enter 建连或在当前会话发起 ICE 重协商，Esc 返回。所有模式都遵守服务端强制中转。官方默认按信令策略选路，不执行 uunet 的主动 TLS 升级；普通中转允许 TURN 和 TURNS；UDP 中转仅使用本端获配的 `turn:` UDP 地址（包括省略 transport 的默认 UDP），不可用时提示失败，不静默切换协议；TLS 中转仅使用服务端提供的 `turns:`。手动中转需要验证权益。TLS 不保证更快，也不保证使用另一台中转服务器。

在网络面板里，按 `Tab` 可查看主控接收分层诊断。切换 TLS 可在线重协商；普通中转、UDP 中转及强制中转下恢复官方默认需要新会话，按 `c` 断开，等显示「未连接」后选中策略按 Enter。断开会中止现有传输。上游被控端把重协商类型 1 解释为 TLS，不能用它表示纯 UDP。

切换间隔至少 5 秒；发出请求不代表切换成功。面板显示本端中转协议、ICE 代次和本端 SCTP 发送统计（不是远端下载重传率）。切换可能中断现有 TCP 流；15 秒仍未确认时，请查看实际协议，必要时退出面板、按 `c` 断开，再从面板选择策略重新连接。自动重连沿用最后确认的手动偏好。TLS 建连失败或升级期间掉线时，下一次重连回退服务端默认策略；自动升级和临时回退不覆盖偏好。

映射页显示服务端跨境标记、实际 ICE 候选类型（任一侧为 `relay` 即经过中转）、ICE RTT 及每秒汇总的 TCP 载荷速率（主控视角，自动切换 B/s、KiB/s、MiB/s）。使用同一设备、端口、方向和文件分别测试两次。日志可筛选 `mapping selected transport`、`mapping sample`、`mapping SCTP` 和 `mapping handshake timeout`；不要公开完整日志或登录文件。

`r` 面板分别显示双端中转协议。远端未上报时显示未知；`#` 指纹只代表中转候选 IP，同一进程内可比较，重启后变化，不代表物理节点。空闲基线取连续两个无 TCP 载荷且无待写入的采样周期后最近 30 个空闲 RTT 的最低值，换路后重置。抖动为相邻 RTT 差值绝对值的平滑值。会话平均速率包括空闲时间，峰值按约 1 秒采样。本地写入耗时包含调度等待。SCTP 接收窗是最近通告值，乱序是跨过 TSN 缺口收到的数据块数，不能直接当作丢包率。

**实验性 SCTP ACK 对照**：主控连接就绪后按 `r`，在网络控制面板按 `a` 循环切换「默认（最多 50 ms）→ 快速（最多 10 ms）→ 立即确认 → 默认」。仅改变本端当前 SCTP 会话的接收确认策略，不重连、不切换线路；新会话恢复默认。立即确认可能增加上行开销，不保证提速。请在同一持续下载中每种模式测试约 60 秒，日志可筛选 `mapping ACK policy applied` 和 `mapping layers`。面板外的 `a` 仍为新增规则。

SCTP 诊断显示本端平滑 RTT、估算 RTO、计入退避的当前 T3 周期（非倒计时）、未确认和待发载荷字节数。DATA 间隔统计覆盖本次 SCTP 关联的所有通道，包含闲置时间，不能直接当作丢包。面板约每秒更新；`mapping SCTP` 日志约每 10 秒汇总区间最大 DATA 间隔和队列采样峰值。对比不同策略时请以实际双端协议为准，选择 UDP 不代表 macOS 一侧也使用 UDP。

分层诊断：`mapping layers` 在传输期间约每秒对照 ICE、DTLS 解密后、SCTP DATA、FILE 完整消息和 TCP 映射载荷。各层包括的协议开销和通道不同，不能直接相减推算丢包。分布桶按字节依次为 ≤4096、4097–65535、65536、65537–65664、更大。`mapping mux` 分别统计解密前后未匹配数据报及缓冲区丢弃。只记录计数、长度和时间，不记录 HTTP 内容。

### 配置文件

| 路径 | 用途 |
|---|---|
| `~/.config/uunet/identity.json` | 本机设备身份(client_id、服务端签发的 device_id) |
| `~/.config/uunet/session.json` | 登录 token(chmod 600,扫码成功后写入) |
| `~/.config/uunet/host.json` | 被控侧拨号白名单 |
| `~/.config/uunet/routes/<device>.json` | 线路偏好（auto / official / relay / udp / tls） |
| `~/.config/uunet/rules/<device>.json` | 按设备的端口映射规则 |
| `~/.uunet/logs/` | 滚动日志 |

## 许可与致谢

uunet 是 [OpenUUYC](https://github.com/djkcyl/openuuyc) /
[omarchyuu](https://github.com/keatsyh/omarchyuu) 实现的移植与改编,本仓库中信令、WebRTC、转发协议的相当一部分代码源自这两个项目。

- **移植部分**(信令、RTC 协商、PB 控制帧、转发协议与传输、在线流程)仍受 [OpenUUYC 版权、出处与许可声明](NOTICE-OpenUUYC)约束,该文件以原文完整保留于 `NOTICE-OpenUUYC`。该声明**不是**开源许可:超出其及适用法律所授范围的权利由原作者保留,互操作相关的使用以其描述的边界为准。
- **uunet 自有原创代码**(ratatui 界面层、NRD 客户端粘合、配置与会话持久化、打包脚本)以 [MIT 许可](LICENSE) 发布。

vendor 依赖与出处细节见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

## 致谢

- **[OpenUUYC](https://github.com/djkcyl/openuuyc)** 原作者 **djkcyl** 及贡献者 —— 原始 Rust 版 UU 远程客户端,uunet 移植的协议实现、契约与代码均来自该项目
- **[omarchyuu](https://github.com/keatsyh/omarchyuu)** —— OpenUUYC 的 Linux 适配,uunet 移植的 ICE/SDP/vendor 接线、转发协议扩展及多数模块以其为基础
- **[webrtc-rs](https://github.com/webrtc-rs/webrtc)** 及 `vendor/` 内的补丁 fork —— WebRTC/SCTP/ICE 基础
- **[ratatui](https://github.com/ratatui/ratatui)** 与 **[ratatui-kit](https://github.com/yexiyue/ratatui-kit)** —— 终端 UI 框架
- **网易 UU 远程** 为网易公司产品;名称仅用于标识互操作目标。uunet 与网易无隶属、认可或认证关系,亦不授予任何使用网易服务的权利
