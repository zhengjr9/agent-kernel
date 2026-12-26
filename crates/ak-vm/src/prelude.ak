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
