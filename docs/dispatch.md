# 单机自动接单

本功能扩展现有人工接力，不改变房间权限和旧版任务协议。只有显式配置的项目、飞书群、发起人和本机安装可以自动执行。设备是完整开发节点，不按前后端职业划分。

## 组件与配置

- Baton 保存任务队列、输入轮次、代码基线清单、交付结果和待发送通知。
- 插件主动连接，使用安装身份领取任务，并在本机准备独立工作区、执行 DSH 会话。
- feishu-bro 接收已验签的群内 @，向 Baton 提交任务，轮询通知并回复原消息。
- 代码和模型凭据留在执行设备；飞书应用凭据只在 feishu-bro。默认不回传完整会话、主机绝对路径或工作目录内容。

服务端增加两个环境变量，必须同时设置；均不设置时关闭自动接单接口，旧功能继续工作：

```dotenv
BATON_BRIDGE_TOKEN=<单独生成的至少32字节随机密钥>
BATON_DISPATCH_CONFIG=/data/dispatch.json
```

密钥文件保持 0600；配置文件需要服务端 UID 可读。以下全为示例，不能照抄为真实授权：

```json
{
  "workerTokens": {
    "local-installation-user-id": "replace-with-independent-private-random-worker-token"
  },
  "projects": [{
    "key": "example-project",
    "urlPrefixes": ["https://project.feishu.cn/example-space/"],
    "chatIds": ["authorized-chat-id"],
    "senderIds": ["authorized-sender-open-id"],
    "workerIds": ["local-installation-user-id"]
  }]
}
```

项目 key 必须与本机项目配置一致。URL 前缀按 HTTPS 主机和完整路径段匹配，不以字符串包含关系授权。每项授权名单必须非空。未知项目、多个项目同时匹配、陌生群或发起人一律不执行。`projects: []` 可以部署并连通接口，但不会接受任何任务，适合首次等待配置。

本机安装 ID 位于 `~/.dsh/baton/identity.json`，只能放进私有授权配置，不要写进公开示例。不要复制身份文件到其他电脑；现有连接模型会让同身份的新连接替换旧连接。`workerTokens` 为每台获准安装指定独立随机令牌，至少 32 字符，本机私有 `projects.json` 的 `workerToken` 必须一致。房间共享密钥不能代替此令牌；所有 `job.*` 操作另验设备令牌，因此知道另一设备的 UUID 也不能领取它的任务。

feishu-bro 同时配置 `BATON_BASE_URL` 和相同的 `BATON_BRIDGE_TOKEN`。跨主机必须使用 HTTPS；私有 token 不出现在 URL、命令行参数或日志中。

## 基线与工作区

插件 0.4.0 起可在顶栏「自动接单配置」中管理本机项目、复用已有工作目录、读取本地 Git 引用并明确选择基准和交付目标分支。项目保存后重载插件生效，不会启动任务或改变当前加载的 Worker；「仅关闭接单」可在仓库不可用时独立保存关闭状态，保留原项目配置。该入口复用本机已注册的私有执行凭据，不向界面返回密钥。云端的项目、群、发起人和设备授权仍由管理员独立配置。

本机项目配置明确指定仓库、`baseRef` 和 `targetRef`。项目没有配置或基线不存在时，不允许猜测 `main`、`master` 或 `dev`。任务准备阶段先固定基准提交 SHA，然后创建任务专属分支和独立 Git worktree；不对日常工作目录执行 checkout、reset 或清理。

同一任务的追问和返工沿用原会话、分支、工作区和 SHA。服务端拒绝用新 manifest 覆盖原基线。工作区留待验收，第一版不自动删除、推送、合并或发布任务产生的业务改动。

工作目录限制是项目执行约定，并不自动构成操作系统沙箱。DSH 自身执行权限仍须由设备所有者配置；不要把云端控制权或飞书应用凭据交给本机会话。

## 状态与恢复

插件 0.5.0 起，Baton 顶栏的时钟图标「自动任务」每两秒读取本机已接单记录，展示项目、轮次、状态、仓库准备阶段和安全的失败分类。该列表与人工接力收件箱独立，断线或关闭接单时也可查看历史；查询不会改写检查点或触发恢复。工作区和资料准备完成后才创建 DSH 会话，会话 ID 保存后可直接「打开会话」。仅显示元数据，不向列表返回资料正文、Prompt 或凭据，不向飞书发送本机会话 ID、路径与原始异常。

旧版本没有保存的异常无法通过升级还原。`needs_review` 会暂停进一步接单，已有目录和会话保留。插件 0.6.0 配合服务端 0.2.2、feishu-bro 0.2.1，可在任务中选择「结束并移除」：确认 Agent、队列与待批准操作已停止后，先保存私有结束意图，再由服务端原子标记 `cancelled` 并释放设备占用与链接去重，收到确认后才从本机列表移除。原任务和本机检查点留档，工作区、分支、文件和会话不删除。已知会话仍活动或状态无法读取时拒绝操作；已删除的会话不会永久阻塞。

结束确认断线或本机落盘失败时，保留结束意图并使用相同事件 ID 重试确认；不会重跑业务 Prompt，也不会因为另一个需要检查的任务阻止已授权的结束确认。其他未处理的 `needs_review` 仍会暂停接单。要重新开始，请在飞书**新发一条消息**贴工作项链接并 @ 机器人，新任务使用新 ID 和独立工作区；不能回复已结束任务来重新打开它。原消息重投仍关联已结束的旧任务。禁止直接删除 jobs.json 或 dispatch.lock 绕过检查。飞书人工检查通知仍显示 `failed`，明确结束则显示 `cancelled`。

`queued → claimed → running → awaiting_input / delivered / failed`

人工确认结束：`claimed / running / awaiting_input / needs_review → cancelled`，保留原归属与审计记录，不能通过普通更新或旧任务补充输入重新打开。

插件 0.5.1 对没有保存 session ID 的记录显示「尚无可定位的 DSH 会话记录」，不把缺少记录当作会话不存在的证据。会话创建或重命名中断时，可能已经存在 DSH 会话，因此明确提示创建结果未确认，先人工核对，不创建替代会话或重试 Prompt。

`delivered` 表示待验收，不代表已合并或已上线。`awaiting_input` 等待用户补充，后续输入形成下一轮。`needs_review` 表示提交或恢复结果不确定，禁止自动重跑。进程掉线不能证明任务未执行；服务端保留归属，原节点回来核对。

通知先保存到 SQLite，发送前原子标记 `sending`，成功后标记 `sent`。如果进程在发送期间中断，保持 `sending`，不自动重发。管理员核对飞书是否已收到后，可以调用受 bridge token 保护的 `notificationRetry` 明确重试，或 `ack` 确认已送达。这一处理避免用无限重试制造重复通知。

## HTTP 与 Worker 协议

服务端 bridge 是 `POST /api/dispatch`，使用 Bearer token，正文为 `{action,data}`。支持 `submit`、`input`、`bind`、`notifications`、`notificationClaim`、`notificationRetry`、`ack`。请求正文上限 32 KiB。`bind` 将机器人回复消息关联回原任务；群、发起人和项目仍需通过授权。

Worker 在已有认证 WebSocket 上使用 `job.claim`、`job.update`、`job.inputs`、`job.inputAck`、`job.list`，每条请求另带本机独立 `workerToken`，该值不写入任务或发送给模型。自动接单队列与旧版手动 `task.*` 接力分离，避免把人工批准自动改成后台执行。旧版房间依然采用可信团队共享密钥，自动接单增加独立设备凭据；本版不提供陌生人众包。

## 发布与验收

Rust 服务端只发布容器／二进制，绝不发布到 npm。npm 只发布 `@ohmynpm/dsh-baton`，从脱敏暂存目录打包，确认不包含本机 patch、身份、配置、密钥、会话或工作区。

上线前使用虚构身份和临时 Git 仓库验证：重复提交、同时领单、独立工作区、固定 SHA、第二轮输入、基线不可变、崩溃不重跑、通知不重复、旧版人工接力正常。真实工作项验收应在明确设置项目和分支后由用户在获准群内触发，不通过读取历史私聊猜测配置。
