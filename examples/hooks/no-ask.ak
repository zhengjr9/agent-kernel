\ tool.call 策略 Hook：完全禁止 ask 工具
drop swap drop "ask" = if "ask blocked by policy" emit 0 else 1 then
