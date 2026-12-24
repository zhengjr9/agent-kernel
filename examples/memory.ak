\ Agent 记忆：节点本地 KV（需要 --caps kv），同一节点上后续任务能读到
"runs" kv@ dup "" = if drop 0 else num then 1 +
dup "runs" swap kv!
"this node has run me " swap cat " time(s)" cat emit cr
