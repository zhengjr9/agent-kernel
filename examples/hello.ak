\ 最简单的任务：打印节点名和一段计算
"hello from " node cat emit cr
: sq dup * ;
"1..10 的平方: " emit 11 1 do i sq . loop cr
