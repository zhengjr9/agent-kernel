\ tool.call 策略 Hook：栈上是 ( 任务id 工具名 参数 )
\ 拒绝提示词超过 200 字符的 ask，其余放行。栈顶为 0 即拒绝。
rot drop swap "ask" = if len 200 < dup not if "ask prompt too long, denied" emit then else drop 1 then
