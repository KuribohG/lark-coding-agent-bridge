# 独立模型 API 服务

首次配置可先阅读[用户手册：模型与账号](user-guide/models-and-accounts.md)。

加载本功能的 Bridge 可在根配置 `model_services` 中保存模型服务，供筛选、分类等直接 API 调用，也可作为 Pi/Codex 的 Responses provider 或 Antigravity 的 Gemini provider。Provider 列表只展示这里实际配置的服务。配置不依赖 Claude/Codex profile，不启动 Agent，也不继承其工具或会话。支持 Responses 和 Gemini 原生 API；直接筛选调用仍要求 Responses 入口。

## 配置

在 `config.toml` 中添加服务：

```toml
[model_services.screening]
protocol = "responses"
baseUrl = "https://api.example.com/v1"
model = "your-screening-model"
apiKey = { source = "env", id = "SCREENING_API_KEY" }
```

在已选中的 `monitors.toml` 配置对应来源：

```toml
[sources.lark]
executorProfile = "claude"
analysisModel = ""
triageService = "screening"
triageModel = ""
```

示例只展示相关字段；保留实际的 profile、授权、目标话题和启用配置。`baseUrl` 是 HTTPS API 根地址，请求时添加 `/responses`，不要填写完整 `/responses` 路径。地址不能包含用户名、密码、查询参数或片段。默认模型必填，服务名称为 1–64 位字母、数字、下划线或横线，并以字母或数字开头。

服务名区分大小写。`native` 和 `default` 是保留值，分别表示使用 CLI 自己的账号和在聊天中继承上层设置。它们不能作为服务名。

**旧配置迁移**　升级前检查 `config.toml`。如果已有 `[model_services.native]` 或 `[model_services.default]`，请先备份配置，将服务及其子表重命名为未占用的名称，例如 `[model_services.native-gateway]`。同步更新指向该服务的 `run.provider`、`launch.provider`、`服务名/模型`、网关限额及助手的 `triageService`，在原来需要此服务的聊天中用 `/model` 重新选择。保留本意是使用原生账号的 `provider = "native"` 和表示继承的聊天设置。Bridge 无法推断旧选择的意图，加载到冲突服务名时会提示重命名，原文件保持不变。

同一服务可同时供直接 API 和 Agent 使用。Agent 的 Provider 与模型名是两个独立设置：
Provider 来自 `run.provider`（或聊天里的 `/model` 卡片），模型名原样传给网关。

```toml
[agents.agy.run]
provider = "screening"
model = "your-screening-model"   # 不需要 provider 前缀
```

也仍然接受一次性的 `provider/model` 写法：

```text
/model screening/your-screening-model
```

在飞书中发送 `/provider` 可直接打开切换卡片；下拉选项来自 Bridge 的 Provider
registry，并按当前 Agent 的 `supports()` 能力过滤，不需要在卡片代码里维护品牌分支。

选择一个 Provider 后，任何没有被其他服务认领的模型名都会绑定到它；不支持该 Agent
的服务不会出现在列表里。未设置 `provider` 时：只有一个支持该 Agent 的服务就直接
绑定它；有多个服务则报错，要求显式指定，或设置 `provider = "native"` 让 CLI 使用
自己的账号与配置（不会静默回退）。带上下文后缀的模型名（如 `deepseek-flash[1m]`）
原样传给网关。

未指定模型（`跟随默认`）时，按运行时切换 Provider 的 Agent（如 Pi）会默认绑定
唯一支持它的服务及其默认模型，避免退回到 Agent 自己未托管的凭据配置；启动时固定
Provider 的 Codex 不受影响。

Pi 会在每次运行时通过临时 extension 注册该 provider；Codex 在启动时通过专用目录
的 `config.toml` 合并 endpoint、`env_key` 和默认模型，保留其他原生配置。两者都只把凭据放进子进程
环境，不写进命令行参数或生成的 provider 文件。Responses 服务当前支持 Pi 和
Codex，不兼容 Claude Code 的 Anthropic Messages 协议。

Codex 的 `launch.provider` 指定服务名；只有一个服务时可以省略。Provider 名称直接使用
`model_services` 中的名称，不另造 ID。运行期间只允许切换当前 Provider 的模型；切换
Provider 需要修改启动配置并重启 bridge。旧的聊天覆盖不会让普通请求失败，而是提示
未切换并继续使用当前 Provider。默认 Codex 目录为 bridge 全局的 `<agent_home_root>/codex`（见 `[state]`），不继承
命令行的 `~/.codex/config.toml`；其他 Codex 选项可在此专用配置中维护。

OpenAI 官方账号使用 Agent 自身的 OAuth，不进入 Bridge 的 API Key Provider 列表：

```text
/model gpt-6.1-sol
```

Codex 使用原生 OpenAI provider。Pi 应使用其自身的
`openai-codex/gpt-6.1-sol` 模型选择。两者分别复用各自的官方账号登录态；未登录时
会在 Agent 启动阶段报授权错误，Bridge 不会改用其他 provider 或借用第三方密钥。

`apiKey` 只接受引用，不能填写明文密钥：

- `{"source":"env","id":"SCREENING_API_KEY"}`：读取 Bridge 进程环境中的变量。
- `{"source":"file","id":"/absolute/private/model-api-key"}`：读取 UTF-8 普通文本文件，去除首尾空白。文件不超过 64 KiB，值不能包含控制字符。

环境变量需要在启动 Bridge 前设置。凭据在加载服务时读取，会话助理在每次筛选启动时重读；可更新文件完成轮换；网页、配置和 `list` 只展示引用，不返回密钥内容。这里不自动回退到 `OPENAI_API_KEY`、Codex home 或其他服务的凭据，也不加载 `.env` 或执行凭据命令。

可选 `headers` 用于服务商要求的额外请求头，每个值同样使用环境变量/文件引用：

```json
{
  "headers": {
    "X-Tenant": { "source": "env", "id": "MODEL_TENANT" }
  }
}
```

`Authorization`、`Content-Type` 和连接/长度相关头由客户端管理，不能在这里覆盖。配置校验拒绝重复头名、非法头名和未知字段。模型请求沿用原有超时、取消、流式响应和禁止重定向的行为。

## 一个 provider 的多协议入口

`protocol` 和 `baseUrl` 定义默认入口；`endpoints` 可为其他协议指定独立地址和默认模型，复用同一个凭据引用。
例如同一服务的 Responses 地址是 `https://gateway.example/v1`，Gemini 入口是 `https://gateway.example`。
Antigravity 的 SDK 会在 Gemini 地址后添加 `/v1beta/models/...`，并要求配置对应模型的 `contextWindow`。
完整配置与 high-five 接入方式见 [Antigravity 后端](antigravity.md)。不会根据品牌名或 Responses URL 猜测原生入口。

模型选择器按后端支持的协议过滤 provider。打开选择器时可以发现远端模型；运行中的任务只使用缓存，不因元数据刷新而改变已选模型。
Gemini-only 服务不会出现在筛选服务列表中；额外配置 Responses 入口后即可用于筛选。

## 管理入口

本地工作台新增“模型 API 服务”，可添加、编辑、检查和删除服务，再在会话助理中选择“筛选模型服务”。API Key 输入框填写变量名或文件路径。正在被会话助理引用的服务不能删除，即使助理当前关闭；先更改筛选服务即可删除引用，删除操作不会删除凭据文件。

也可用 CLI 管理。`service.json` 的内容是上面 `screening` 内的单个服务对象：

```sh
lark-channel-bridge model-service configure screening /absolute/path/service.json
lark-channel-bridge model-service list
lark-channel-bridge model-service check screening
lark-channel-bridge model-service remove screening
```

每个子命令支持 `--config /absolute/path/bridge/config.toml`。保存仅校验配置结构；`check` 还检查凭据是否可读取。两者均不请求模型，因此不代表远端模型或授权已经验收。服务配置通过配置锁合并保存，不会覆盖其他服务或 profile。运行新版 supervisor 时，所选服务配置变化会使助理重载，正在进行的旧任务沿用助理现有的取消处理；CLI 写入在下一次配置检查时生效。单 profile 进程的服务配置遵循其原有启动和后台模块行为。

## 模型选择

| 配置 | 筛选行为 |
| --- | --- |
| 设置 `triageService` | 只使用该独立服务；不存在或凭据无效就报错，不回退。 |
| 独立服务且 `triageModel` 省略或为空 | 使用服务的 `model`，与 `analysisModel` 无关。 |
| `triageModel` 非空 | 只覆盖筛选模型，endpoint 和凭据仍来自所选服务。 |
| 没有 `triageService` | 开启助理时报错；不读取 Codex profile 的 Responses 配置。 |

`analysisModel` 和 GitLab CI 的执行模型仍属于原生 Agent 任务设置，不读取 `model_services`。飞书授权和通知身份始终属于执行 profile。只安装和配置 Claude 的用户现在也可设置独立筛选服务，无需创建 Codex profile。

服务配置位于 version 3 TOML 的 `model_services`。旧 Bridge 无法加载主 TOML；切换前需完成各实例升级。推送或打包不会自动切换正在运行的 Bridge。
