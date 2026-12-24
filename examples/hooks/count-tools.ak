\ tool.call 观察 Hook：用 kv 统计每种工具的调用次数（注册时 --caps kv），总是放行
\ 栈上是 ( 任务id 工具名 参数 )
drop swap drop
"tool:" swap cat dup kv@ dup "" = if drop 0 else num then 1 + kv!
1
