\ 递归阶乘，演示词定义和 recurse
: fact dup 1 > if dup 1 - recurse * then ;
"20! = " emit 20 fact . cr
