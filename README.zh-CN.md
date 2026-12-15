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

### 对照测试跨境线路（0.3 开发版）

连接时查询账号会员类型及签名权益表。`c` 使用本设备上次成功选择的策略，新设备默认智能选路。智能模式先按服务端策略连接；仅当房间明确为跨境、实际使用中转、跨境及中转权益均有效、服务端未禁用自动切换且提供 TURNS 时，才尝试一次 TLS 重协商。境内和直连不主动切换。若无法验证权益，仍可尝试服务端默认连接，但不会发送未验证的权益。按 `r` 打开网络控制，↑/↓ 选择策略，Enter 建连或在当前会话发起 ICE 重协商，Esc 返回。自动模式始终遵守服务端强制中转；普通中转允许 TURN 和 TURNS；TLS 中转仅使用服务端提供的 `turns:`。手动中转需要验证权益。TLS 不保证更快，也不保证使用另一台中转服务器。

切换间隔至少 5 秒；发出请求不代表切换成功。面板显示本端中转协议、ICE 代次和本端 SCTP 发送统计（不是远端下载重传率）。切换可能中断现有 TCP 流；15 秒仍未确认时，请查看实际协议，必要时退出面板、按 `c` 断开，再从面板选择策略重新连接。自动重连沿用最后确认的手动偏好。TLS 建连失败或升级期间掉线时，下一次重连回退服务端默认策略；自动升级和临时回退不覆盖偏好。

映射页显示服务端跨境标记、实际 ICE 候选类型（任一侧为 `relay` 即经过中转）、ICE RTT 及每秒汇总的 TCP 载荷速率（主控视角，自动切换 B/s、KiB/s、MiB/s）。使用同一设备、端口、方向和文件分别测试两次。日志可筛选 `mapping rights`、`mapping route policy` 和 `mapping sample`；不要公开完整日志或登录文件。

### 配置文件

| 路径 | 用途 |
|---|---|
| `~/.config/uunet/identity.json` | 本机设备身份(client_id、服务端签发的 device_id) |
| `~/.config/uunet/session.json` | 登录 token(chmod 600,扫码成功后写入) |
| `~/.config/uunet/host.json` | 被控侧拨号白名单 |
| `~/.config/uunet/routes/<device>.json` | 线路偏好（auto / relay / tls） |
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
