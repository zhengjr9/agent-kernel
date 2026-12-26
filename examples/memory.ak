\ Agent 记忆（需要 --caps kv）：存在控制面里，默认每个 Pod 自己一份；
\ 用 --kv-scope 名字（spec.agent.memory.scope）时同一个命名空间里的 Pod 共用
"runs" kv@ dup "" = if drop 0 else num then 1 +
dup "runs" swap kv!
"I have been run " swap cat " time(s)" cat emit cr
