# srvman

一个只做一件事的容器 PID 1：读取 YAML，启动服务，管理服务，按配置重启服务。

没有 systemd，没有 socket activation，没有额外的编排层。整个程序是单个 Rust 二进制，静态链接 musl，可以直接放进 `scratch` 镜像。

## 设计取舍

- **单线程事件循环**：`signalfd` + `poll`，不引入 async runtime，也不创建线程。
- **PID 1 职责**：屏蔽并处理 `SIGCHLD` / `SIGTERM` / `SIGINT` / `SIGQUIT`，集中 `waitpid(-1)` 回收所有子进程，包括被服务遗弃的孤儿进程。
- **进程组**：每个服务用 `setpgid(0, 0)` 放进独立进程组。停止服务时向整个进程组发信号，shell 启动的子进程不会漏掉；服务主进程退出后，进程组里残留的进程会被清理。
- **启动时机**：`autostart` 决定是否随 srvman 启动，`start_delay_ms` 决定延迟多久；依赖的延迟会顺延依赖它的服务。`depends_on` 只保证启动顺序，不做健康检查。`ctl start` 是立即启动，不受延迟影响。
- **重启**：`always` / `on-failure` / `never`。手动 `stop` 会取消自动重启；手动 `restart` 先发 `SIGTERM`，等旧进程退出后再拉起，避免端口冲突。`stop` / `restart` 等待超过 `stop_timeout_ms` 后会向进程组发 `SIGKILL`，不会无限等待。
- **控制面**：Unix socket，权限 `0600`，只有属主能连接。默认先尝试 `/run/srvman.sock`，不可用（例如普通用户没有 `/run` 写权限）时回退到 `$XDG_RUNTIME_DIR/srvman.sock`。协议是“一行文本请求，一行 JSON 响应”，用 `socat` 也能操作。

## 构建

需要 Linux x86_64、Rust 的 musl target，以及 `musl-gcc`：

```sh
rustup target add x86_64-unknown-linux-musl
# Debian/Ubuntu 的 musl-gcc 在 musl-tools 包里
```

仓库里的 `.cargo/config.toml` 已经把默认 target 设为 musl，直接编译即可：

```sh
cargo build --release
```

产物：

```text
target/x86_64-unknown-linux-musl/release/srvman
```

它是 static-pie，静态链接 musl，不依赖 glibc，也不依赖目标镜像里的任何 `.so`。

## 配置

主配置只负责告诉 srvman 去哪个目录找服务配置：

```yaml
# /etc/srvman.yaml
services_dir: /etc/srvman.d
```

`services_dir` 可以是相对路径，相对主配置文件所在目录解析。

每个服务一个文件，**文件名去掉 `.yaml` / `.yml` 就是服务名**，文件里不再写 `name`：

```yaml
# /etc/srvman.d/db.yaml
command: ["/usr/local/bin/db", "--data", "/var/lib/db"]
restart: always
restart_delay_ms: 2000
stop_timeout_ms: 10000
```

```yaml
# /etc/srvman.d/app.yaml
command: /usr/local/bin/app --port 8080
working_dir: /app
env:
  RUST_LOG: info
  DATABASE_URL: postgres://db/app
depends_on: [db]
start_delay_ms: 500
restart: on-failure
```

```yaml
# /etc/srvman.d/worker.yaml
command: ["/usr/local/bin/worker"]
autostart: false
restart: never
```

只读取目录下的 `.yaml` 和 `.yml` 文件，其他文件忽略；服务按文件名排序。目录为空、文件名重复、写了 `name`、命令为空、依赖未知或依赖成环，都会直接导致 srvman 退出，而不是带病运行。

服务字段：

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `command` | 必填 | 字符串表示交给 `/bin/sh -c`；数组表示直接 exec，不经过 shell |
| `working_dir` | 继承 srvman | 工作目录 |
| `env` | 空 | 追加到继承环境之上的环境变量 |
| `autostart` | `true` | srvman 启动时是否自动启动 |
| `start_delay_ms` | `0` | 自动启动延迟，单位毫秒 |
| `restart` | `on-failure` | `always`、`on-failure`、`never` |
| `restart_delay_ms` | `1000` | 重启前固定等待时间 |
| `stop_timeout_ms` | `5000` | 停止时等待多久后 `SIGKILL` |
| `depends_on` | 空 | 启动顺序依赖；只影响启动顺序，不级联停止 |

### Specifier 展开

`command`、`working_dir` 和 `env` 的值支持一组简化的 systemd 风格 specifier：

| Specifier | 含义 |
| --- | --- |
| `%h` | 当前用户 home。`$HOME` 为空时，root 用 `/root`，其他用户用 `/` |
| `%u` | 当前用户名。优先 `$USER`、`$LOGNAME`，否则 root 或数字 UID |
| `%U` | 当前有效 UID |
| `%H` | 主机名。优先 `$HOSTNAME`，否则读 `/proc/sys/kernel/hostname` |
| `%t` | `$XDG_RUNTIME_DIR`，未设置时为 `/run` |
| `%%` | 一个字面量 `%` |

例如：

```yaml
command: ["%h/bin/app", "--config", "%h/.config/app.yaml"]
working_dir: "%h"
env:
  APP_HOME: "%h"
```

不认识的 `%x` 原样保留，因此 `date +%s` 这类 shell 命令不会被误改；只有上面列出的序列会被替换。服务名、`depends_on` 和主配置文件本身不做展开。

完整示例见 [examples/srvman.yaml](examples/srvman.yaml) 和 [examples/services/](examples/services/)。

## 使用

```sh
/srvman --config /etc/srvman.yaml
```

也可以用环境变量：

```sh
SRVMAN_CONFIG=/etc/srvman.yaml SRVMAN_SOCKET=/run/srvman.sock /srvman
```

不指定 `--socket` 或 `SRVMAN_SOCKET` 时，按顺序尝试：

1. `/run/srvman.sock`
2. `$XDG_RUNTIME_DIR/srvman.sock`

第一个能成功 bind 的路径会被采用；`srvman ctl` 也按同样顺序查找，连接失败或权限不足就尝试下一个。实际使用的路径会打印在启动日志第一行。

指定了 `--socket` 或 `SRVMAN_SOCKET` 时只使用该路径，不再回退。

控制：

```sh
/srvman ctl list
/srvman ctl status app
/srvman ctl start app
/srvman ctl stop app
/srvman ctl restart app
```

做一个 `srvmanctl` 符号链接后可以少打几个字：

```sh
ln -s /srvman /usr/local/bin/srvmanctl
srvmanctl list
```

直接走 socket（把路径换成启动日志里实际使用的那个）：

```sh
printf 'list\n' | socat - UNIX-CONNECT:/run/srvman.sock
```

响应示例：

```json
{"ok":true,"data":[{"name":"app","state":"running","pid":42,"restarts":0,"last_exit":null,"autostart":true,"restart":"on-failure","pending_in_ms":null}]}
```

## 在容器里运行

先在宿主机执行 `cargo build --release`，再把静态二进制放进镜像：

```dockerfile
FROM scratch
COPY target/x86_64-unknown-linux-musl/release/srvman /srvman
COPY examples/srvman.yaml /etc/srvman/srvman.yaml
COPY examples/services /etc/srvman/services
# 再把你的静态服务二进制 COPY 到 /usr/local/bin
ENTRYPOINT ["/srvman", "--config", "/etc/srvman/srvman.yaml"]
```

把 Dockerfile 放在 `srvman/` 目录，并在该目录构建：

```sh
docker build -t myapp .
```

`COPY` 使用的是宿主机上的 `target/x86_64-unknown-linux-musl/release/srvman`，镜像里没有 Rust 工具链。二进制静态链接，不再受宿主机和镜像 glibc 版本影响。

`scratch` 里没有 `/bin/sh`，所以示例服务的 `command` 要么改成数组形式，要么在镜像里另外放入一个 shell；`examples/services/app.yaml` 目前是字符串形式，仅作配置示例。

## 行为边界

- `depends_on` 只保证依赖先启动，不等待端口就绪，也不做健康检查。需要就绪判断时，应在服务自身或入口脚本里解决。
- 关闭时所有服务同时收到 `SIGTERM`，等待各自 `stop_timeout_ms` 中最长的一个，然后统一 `SIGKILL`；不会按依赖反序停止。
- 重启使用固定延迟，没有指数退避，也没有重启次数上限。配置写错导致秒退时，请用 `restart_delay_ms` 控制频率。
- 服务日志直接继承 srvman 的 stdout/stderr，不落盘、不轮转、不按服务加前缀。
- 修改 YAML 后需要重启 srvman（通常就是重启容器），没有配置热加载。
- 不切换用户、不设置 rlimit、不创建 cgroup，这些交给容器运行时。
- srvman 必须以 PID 1 运行。不要再叠加 Docker 的 `--init`，否则会出现两个 PID 1 管理器。

## 文件

```text
srvman/
├── .cargo/
│   └── config.toml      # 默认 musl target 和 musl-gcc linker
├── examples/
│   ├── srvman.yaml          # 主配置
│   └── services/            # 每个文件一个服务
│       ├── app.yaml
│       ├── db.yaml
│       └── worker.yaml
├── Cargo.toml
└── src/
    ├── main.rs          # 参数分派：srvman / srvman ctl
    ├── config.rs        # 主配置、服务目录、校验、拓扑排序
    ├── specifier.rs     # %h / %u / %U / %H / %t / %% 展开
    ├── socket.rs        # 控制 socket 路径候选
    ├── srvman.rs        # PID 1 事件循环、进程管理、服务状态机
    └── ctl.rs           # 控制客户端
```
