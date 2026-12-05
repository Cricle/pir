# 验证底线（`--check`）

普通的 `normal` 运行没有正确性保证：工具错误只是一个结果，循环会继续。`--check`
增加了这一保证——在声明的命令真正被执行并成功之前，运行不算完成。

```bash
pir -p "fix the duration parser" --check "cargo test duration"
pir -c --check "cargo test" --check "cargo clippy -- -D warnings"
```

## 它做什么

声明的命令成为该运行的执行契约，与 plan lane 使用的是同一道闸门：

- **命令必须真正运行。** 需要一个退出码为零的工具结果。口头说“已验证”或对正确性
  进行推理不算数。
- **必须在最后一次变更之后运行。** 验证、再编辑、然后声称完成会被拒绝——只有在
  此后没有任何更改时，证据才有效。
- **必须逐字匹配。** 实际执行的命令字符串必须等于声明的字符串之一（去除首尾空白）。
  `cargo test` 不满足 `cargo test --all`。因此 prompt 会写明精确的命令。
- **它是有界的。** 三次提醒之后，运行可以结束，但会被报告为
  **UNVERIFIED**，而非已验证的工作。

## 退出状态

UNVERIFIED 运行仍会把模型的答案打印到 stdout——答案是真实的，只是缺少证据——
所以只检查退出状态的调用方会把“声称完成”读成“已验证完成”。因此 `pir print`
退出码为 **3**（而非 0），并向 stderr 打印一行指明该闸门：

```text
pir: run finished UNVERIFIED — the declared --check was never satisfied. The output above is the model's claim, not a verified result.
```

`1` 保持其含义：请求本身失败（`stopReason: "error"`，或文本模式下被截断的最终响应）。
在能够验证**之前**就失败的运行报告该失败，而非 `3`：“请求中断”优先于“未带证据
便完成”，而且被截断的答案根本没有完成。因此脚本仅凭退出码就能区分
“运行中断”（1）、“运行完成但未证明工作”（3）与“已验证”（0）。

## 为什么是参数，而不是设置

验证器是逐项目的——这个仓库是 `cargo test`，下一个是 `npm test`——
所以它不是机器范围的偏好。它**随 session** 持久化：在 `-c`/`--resume` 时再次传入
会替换已存储的列表；不传入则 session 保留启动时的 checks。这里刻意没有
`settings.json` 键（67 个扁平键已经太多了）。

## 它不做什么

- 它不会替你选择命令。`--check` 是唯一事实来源；
  模型无法挑一个更弱的 check 来通过。
- 它不对 `foreman` 或 `plan` 设闸门。Foreman 有自己的独立
  reviewer；plan 在审批时安装已批准计划的契约。声明的 check 底线只在普通的
  `normal` 运行中生效，且当真实计划契约处于激活状态时绝不会替换它。
- 它不影响没有 `--check` 的运行。未声明任何内容时，行为
  与底线存在之前逐字节相同。
