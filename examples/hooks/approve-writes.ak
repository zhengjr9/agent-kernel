\ tool.call 治理 Hook：写操作（非 GET 的 http / api）交给人批准，其余放行。
\ event 里有全部参数：args 的第一个是方法，第二个是 URL 或路径。
event "tool" get -> tool
event "args" get -> args
tool "http" = tool "api" = or if
  args 0 get upper "GET" = if 1 else "approval: " args 1 get cat then
else 1 then
