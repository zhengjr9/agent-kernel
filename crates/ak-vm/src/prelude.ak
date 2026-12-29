\ AgentScript 标准库：每个程序前面都会载入。只用内置的词，不用工具。
\ 一行一个定义（`vocabulary()` 按行首的 ": 名字" 列出这些词）。
: nip swap drop ;
: tuck swap over ;
: -rot rot rot ;
: 2dup over over ;
: 2drop drop drop ;
: ?dup dup if dup then ;
: neg 0 swap - ;
: abs dup 0 < if neg then ;
: min 2dup > if swap then drop ;
: max 2dup < if swap then drop ;
: <> = not ;
: <= > not ;
: >= < not ;
: 1+ 1 + ;
: 1- 1 - ;
: empty? len 0 = ;
: first 0 get ;
: last -1 get ;
: sum 0 swap for + next ;
: ok? error? not ;
: error-msg "error" "" get-or ;
: assert swap if drop else throw then ;
: lines "\n" split ;
: words " " split ;
: unlines "\n" join ;
: say emit cr ;
\ 高阶的词：xt 是 `[: … ;]` 或 `' 名字`。映射按值处理（键不变），遍历映射的 each 给 xt 键和值。
: each -> f for f execute next ;
: map -> f dup type "map" = if { } swap for f execute put next else [ ] swap for f execute push next then ;
: filter -> f dup type "map" = if { } swap for 2dup nip f execute if put else 2drop then next else [ ] swap for dup f execute if push else drop then next then ;
: reduce -> f swap dup type "map" = if for nip f execute next else for f execute next then ;
: sort-by -> f dup f map sort-keyed ;
: times -> f 0 do f execute loop ;
: any? -> f dup type "map" = if values then 0 swap for f execute or next ;
: all? -> f dup type "map" = if values then 1 swap for f execute and next ;
