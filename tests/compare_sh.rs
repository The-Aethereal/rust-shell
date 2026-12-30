//! Differential tests: the same scripts run in pitot and in dash, and the
//! results must be the same.
//!
//! dash is `/bin/sh` on Debian and Ubuntu, and macOS has it as well. The
//! scripts keep to what dash and current bash agree on. (bash 3.2, which is
//! `/bin/sh` on macOS, differs from both in rare cases such as `''$x`.) So
//! `echo` never gets a backslash or `-n`, and a status that POSIX only
//! describes as "greater than zero" is tested with `||`.
//! To check a new case, run bash in pitot's place, where it acts as `sh`:
//!
//! ```text
//! PITOT_TEST_BIN=/bin/bash cargo test --test compare_sh same
//! ```

mod common;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The shell to compare with.
fn reference() -> &'static Path {
    let dash = Path::new("/bin/dash");
    if dash.exists() {
        dash
    } else {
        Path::new("/bin/sh")
    }
}

/// Scripts by topic. `args` prints each of its arguments in angle brackets,
/// and `noshebang` and `locked` are described in `Bench::new`.
const SAME: &[(&str, &[&str])] = &[
    (
        "quoting",
        &[
            r#"args 'a  b' "c  d" e"f g"'h i'j"#,
            r#"args '' "" ''"""#,
            r#"args 'it'\''s' "it's" 'say "hi"' "say \"hi\"""#,
            r#"args 'a\b' "a\b" "a\\b" 'a\\b'"#,
            r#"args '$x' "\$x" \$x '`' "\`""#,
            r#"args "a;b|c&d<e>f(g)#h" ';' '|' '&&'"#,
            "args 'two\nlines' \"two\nlines\"",
            "args 'tab\there' tab\there",
            r#"'args' "a"; "ar"gs b; \args c; a'r'gs d"#,
            r#"""; echo $?"#,
            r#"'args a'; echo $?"#,
            "printf 'a\\377b\\n' | cat; printf '%s\\n' '\u{e9}\u{4e2d}'",
        ],
    ),
    (
        "escapes",
        &[
            r"args a\ b \' \; \| \& \> \< \( \) \# \* \? \[ \~ \\",
            r"args \a\b\c a\\b",
            r#"args "\a \n \' \* \  \\ \$ \}""#,
            r#"x=v; args \$x \\$x "\\$x" "\\\$x""#,
            r"args a\=b; x\=1; echo $?",
        ],
    ),
    (
        "parameters",
        &[
            "x=1; args $x ${x} $x$x ${x}y $xy a$x-b",
            r#"x=1; args "$x" "${x}" "$x y" '$x' "$x"y "'$x'""#,
            "x='a=b'; y=$x; args $y",
            "x=1; x=2; y=$x$x; x=3; args $x $y",
            "_a1=x; args $_a1 ${_a1}",
            "args $ $% a$ '$'a \"$\" \"a$\" $/ \"$ x\"",
            "args $nope \"$nope\" a${nope}b",
            "x=cat; $x a.txt; y='cat a.txt'; $y",
            "x='echo a; echo b | cat > f'; $x",
            "x=\"it's\"; args $x \"$x\"; y='\"q r\"'; args $y",
            "x='$y'; y=1; args $x \"$x\"",
            "false; args $? ${?} \"$?$?\"; args $?",
            "args $# ${#}",
            "args $1 \"$1\" ${1} $3 $5$6 $10 ${10} $11 ${11}x",
            "args \"$0\"",
            "sh -c 'echo $PPID' >p; echo $$ >q; cmp p q; rm p q",
            "echo $$ >p; echo $$ | cat >q; cmp p q; rm p q",
            "args \"[$!]\"; true & wait $!; echo $?",
            "x=1; y=2 z=$x; args $x$y$z",
            "x=a; x=$x$x; x=$x$x; args $x",
            "x=a:~; HOME=/h; y=~/b:~/c; z=k=~; args $y $z",
        ],
    ),
    (
        "field splitting",
        &[
            "x='a  b'; args $x \"$x\" 1${x}2 1\"$x\"2",
            "x=' a b '; args $x; args 1${x}2; args \"$x\"; args ''$x''",
            "x='a\tb\nc'; args $x \"$x\"",
            "x=' '; args $x; args a${x}b; args $x$x; args \"\"$x\"\"",
            "x=; args $x; args a $x b; args \"$x\"; args $x\"\"; args ''$x",
            "x='a b' y=' c'; args $x$y; args $y$x; args $x\"$y\"",
            "x='a b'; y=$x; args \"$y\"; z=\"1 $x 2\"; args \"$z\"",
            "x='a b '; args $x'c d'; args \"c d\"$x",
            "x=a:b; IFS=:; args $x \"$x\"",
            "x='a  b'; IFS=; args $x",
        ],
    ),
    (
        "$@ and $*",
        &[
            "args $@",
            "args $*",
            "args \"$@\"",
            "args \"$*\"",
            "args \"x$@y\"",
            "args x$@y x$*y",
            "args \"x$@$@\"",
            "args \"$@\"\"$@\"",
            "args \"\"\"$@\"",
            "args '' \"$@\" ''",
            "args \" $@ \"",
            "args \"${@}\" \"${*}\"",
            "x=\"$*\"; args \"$x\"; y=$*; args \"$y\"",
            "args a\"$*\"b \"[$#]\"",
        ],
    ),
    (
        "globbing",
        &[
            "args *",
            "args *.txt a* *a* sp*",
            "args */ */* */*.txt sub/*/* */deep/*",
            "args .h* sub/.d* *hidden",
            "args ./* ./sub/* sub//x* link/*",
            "args ?.txt a?txt ???.txt ??",
            "args [ab].txt [a-b].* [!a].txt [!a-b]* [ac-z]*",
            "args nope* */nope [z] nope/* a.txt/*",
            "args '*' \"*\" \\* a\\* '*'.txt \"a\"* a'.'*",
            "args [\\]a]* []a]* [a [ ] a[ [] '['* [[]*",
            "args [a'-'b].txt ['!'a].txt \"[ab]\".txt [\"a\"].txt [b-]*",
            "args dang* */../b.txt",
            "x='*.txt'; args $x \"$x\"; y=$x; args \"$y\"; z=*; args \"$z\"",
            "x='a b*'; args $x; x=a; args $x* \"$x\"*; x='.t?t'; args b$x",
            "x='[ab]'; args $x.txt \"$x\".txt",
            "args **.txt a**t *a*.*x* **",
            "args $4 \"$4\"",
            "cd sub; args * ../*.txt",
            "args [[:alpha:]].txt [![:digit:]]*",
            "echo hi >*.new; echo hi >?; ls",
            "cat *.txt | wc -l; rm *.txt; args *.txt",
        ],
    ),
    (
        "redirection",
        &[
            "echo a >f; echo b >>f; echo c >>f; cat <f; echo d >f; cat f",
            "echo a >| f; cat < f >g; cmp f g",
            ">f; >>g; ls; wc -c <f",
            ">f echo a b; e'c'ho >g c; echo d >h e; cat f g h",
            "echo a >f >g; echo b >f 2>h",
            "cat <a.txt <b.txt",
            "ls nope a.txt >out 2>&1",
            "ls nope a.txt 2>&1 >out | wc -l",
            "ls nope a.txt >out 2>err",
            "ls nope a.txt 2>out 1>&2",
            "ls nope 2>&1 | wc -l",
            "ls nope a.txt >both 2>both; echo $?",
            "echo a 3>f >&3; echo b >&4 4>g || echo bad",
            "echo a 3>&1 >f 1>&3",
            "sh -c 'echo x >&3; echo y >&4' 3>f 4>&3",
            "sh -c 'echo x; echo y >&2; echo z >&5' 5>&1 >f 2>&5",
            "sh -c 'echo x >&3' 3>&1 3>&-; echo $?",
            "echo a >&-; echo $?",
            "cat a.txt >&- 2>&-; echo $?",
            "cat <&-; echo $?",
            "ls nope 2>&-; echo go",
            "cat <missing || echo failed",
            "echo a >nodir/f || echo failed",
            "echo a >sub || echo failed",
            "echo a >f <missing || cat f",
            "echo a <missing >f || ls",
            "cat <missing | wc -c",
            "echo a >&7 || echo bad",
            "sh -c 'echo a' >&7 || echo bad",
            "x='a b'; echo 1 >\"$x\"; echo 2 >c' 'd; echo 3 >e\\ f",
            "x=f; echo 1 >$x; echo 2 >${x}2; echo 3 >\"$x\"3; n=2; echo 4 >&$n",
            "echo a2>f; echo a 2>g; echo a 2 >h; echo \"2\">i; echo \\2>j",
            "echo a>f; echo b>>f; cat<f; echo a >f&&cat f",
            "echo a 1>f 2>g 0<a.txt",
            "HOME=$PWD/sub; echo a >~/f; cat <~/x.txt",
            "sh -c 'echo $0 $#' 1 2 >f 3",
            "echo a > f 2>&1; echo b 2>&1 >> f; cat f",
            "echo hi >/dev/null; echo hi >&2; echo $?",
            "pwd >f; cmp f f; cd sub >g; ls",
            "x=1 >f; args $x; ls f; <a.txt; echo $?",
            "x=1 <missing || echo failed",
            "cat 2>/dev/null <missing || echo failed; echo a 2>/dev/null >nodir/f || echo failed",
            "x=1 2>/dev/null <missing || echo failed; echo a 2>&1 <missing | wc -l",
            "echo a >\"\" || echo failed",
        ],
    ),
    (
        "pipelines",
        &[
            "echo a | cat; cat a.txt | sort -r | tail -n 1",
            "cat a.txt|cat|cat|cat|cat|cat|cat|cat|cat|wc -l",
            "echo a | echo b; echo c | cat - a.txt",
            "true | false; echo $?; false | true; echo $?",
            "sh -c 'exit 3' | sh -c 'exit 4'; echo $?",
            "echo a | exit 3; echo $?; exit 4 | echo b; echo $?",
            "x=1 | x=2; args \"$x\"; x=3 | cat; args \"$x\"",
            "cd sub | cat; ls a.txt; pwd | sed 's/.*\\///'",
            "export x=1 | true; args \"$x\"; unset HOME | cat; ls ~/x.txt",
            "yes | head -n 2; echo $?",
            "yes a | sed 2q | cat; cat a.txt | true; echo $?",
            "echo a >f | cat; cat f; cat <a.txt | cat <b.txt",
            "echo a | cat >f; echo b | cat >>f; sort <f | tail -n 1 >g",
            "nosuch 2>/dev/null | echo b; echo $?; echo a | nosuch 2>/dev/null; echo $?",
            "nosuch | cat; ls nope | cat",
            "echo a |\ncat |\n\n  # comment\n\n cat",
            "echo a | >f; echo $?; ls -l f | wc -l; >g | cat; ls g",
            "x=1 args a | cat; x=5 sh -c 'echo $x' | cat; args \"$x\"",
            "sh -c 'echo e >&2; echo o' 2>&1 | sort",
            "echo a | cat | sh -c 'cat; exit 9'; echo $?",
            "cat big | cat | wc -c; cat big | tail -c 3; cat big | head -c 3",
            "e= ; $e | echo a; echo $?; echo b | $e; echo $?",
        ],
    ),
    (
        "lists",
        &[
            "true && echo a; false && echo b; true || echo c; false || echo d",
            "false && echo a || echo b; true || echo a && echo b",
            "true && false || true && echo a; false || false || echo b && false; echo $?",
            "false && true; echo $?; true || false; echo $?",
            "! true; echo $?; ! false; echo $?; ! sh -c 'exit 7'; echo $?",
            "! true && echo a; ! false && echo b; true && ! false && echo c",
            "! true | false; echo $?; ! false | true; echo $?; false || ! true || echo a",
            "!true; echo $?; echo ! a !; '!' true; echo $?",
            "echo a;echo b ; echo c;",
            "true &&\n\necho a; false ||\n# comment\necho b",
            "false\n\n\necho $?\n",
            "true&&echo a||echo b;false&&echo a||echo b",
            "x=1 && y=2; args $x$y; x=3 || x=4; args $x",
            "exit 3 && echo no; echo no",
            "false || exit; echo no",
            "true && exit 5 || echo no",
        ],
    ),
    (
        "exit status",
        &[
            "",
            "true",
            "false",
            "exit",
            "false; exit",
            "exit 0",
            "exit 7; echo no",
            "exit 255",
            "exit 256",
            "exit 300",
            "sh -c 'exit 5'",
            "echo a; false",
            "false; # comment",
            "false;\n\n",
            "nosuch; echo $?",
            "nosuch",
            "./nope; echo $?; nope/x; echo $?; a.txt/x || echo failed",
            "./a.txt; echo $?; ./sub; echo $?; locked || echo failed",
            "/; echo $?; sub; echo $?; ./dangling; echo $?",
            "false; x=1; echo $?; false; x=$?; args $x $?",
            "e=; false; $e; echo $?; false; $e $e; echo $?; false; >f; echo $?",
            "false; e=; $e args a $?",
            "[ a = a ] && echo same; [ a = b ] || echo differ; test -f a.txt; echo $?",
            "printf 'exit 9\\n' >s; sh s; echo $?; chmod +x s; ./s; echo $?",
            "noshebang a 'b c'; echo $?",
        ],
    ),
    (
        "assignment prefixes",
        &[
            "x=1 sh -c 'echo $x'; args \"$x\"",
            "x=0; x=1 sh -c 'echo $x'; args $x; x=2 args $x",
            "x=1 y=2 sh -c 'echo $x$y'; args \"$x$y\"",
            "x=1 echo a; args \"$x\"; x=2 pwd >f; args \"$x\"",
            "x=1 :; args $x; x=2 export y=3; args $x$y; x=4 unset y; args $x$y",
            "x=1; x=2 :; args $x; x=3 true; args $x",
            "x=1 nosuch; echo $?; args \"$x\"",
            "x='a b' sh -c 'echo \"$x\"'; x=\"c  d\" sh -c 'echo \"$x\"'",
            "e=; x=1 $e; args $x; x=2 $e args a; args $x",
            "PATH=/nope ls; echo $?; ls a.txt",
            "PATH=/nope; ls a.txt; echo $?; echo still",
            "HOME=$PWD/sub cd; ls; args \"$HOME\" >f; wc -l <f",
            "x= sh -c 'echo \"[$x]\"'; x=\"\" y= sh -c 'echo \"${x-unset}\"'",
            "x=* sh -c 'echo \"$x\"'; x=$4 sh -c 'echo \"$x\"'",
            "x=1 >f sh -c 'echo $x'; >g x=2 sh -c 'echo $x'; cat f g",
            "a=b=c; args $a; a==; args $a; 1a=2; echo $?; -a=2; echo $?",
            "'x'=1; echo $?; x'='1; echo $?; \"x=1\"; echo $?; e=x=1; $e; echo $?",
            "args x=1 y=2; echo x=~ a=b",
            "x=1 exit 3",
            "export x=0; x=1 echo a; sh -c 'echo $x'; x=2 sh -c 'echo $x'; sh -c 'echo $x'",
            "x=1 if; echo $?; >f then; echo $?",
        ],
    ),
    (
        "cd and pwd",
        &[
            "pwd; args \"$PWD\"",
            "cd sub; pwd; args \"$PWD\" \"$OLDPWD\"; ls",
            "cd link; pwd; cd ..; pwd; ls a.txt",
            "cd link/deep; pwd; cd ../..; pwd",
            "cd link/..; pwd; cd ./sub/../sub//deep/; pwd",
            "cd sub; cd -; pwd; cd -; cd - >f; cat f",
            "cd link; cd /; cd -; args \"$PWD\"",
            "cd; pwd; cd ~; pwd; cd sub || echo no",
            "HOME=$PWD/sub; cd; pwd; cd deep; cd ~; pwd",
            "cd nope || echo failed; pwd; args \"$OLDPWD\"",
            "cd a.txt || echo failed; cd dangling || echo failed; pwd",
            "cd /; pwd; cd ..; pwd; cd ../../usr/bin/..; pwd",
            "cd .; pwd; args \"$OLDPWD\"",
            "cd sub && cd deep && ls && cd ../.. && ls",
            "cd link; sh -c pwd; sh -c 'echo \"$PWD\"'; ls ..",
            "cd link; pwd -P; pwd -L",
            "cd -P link; pwd; cd -L ../link; pwd",
            "cd -- sub; pwd",
            "cd sub 2>f; cd ..; cat sub/f f",
            "x=link; cd $x; cd \"$OLDPWD\"; pwd",
            "mkdir 'd e'; cd 'd e'; pwd; cd \"$PWD/..\"; pwd; rmdir d\\ e",
        ],
    ),
    (
        "background and wait",
        &[
            "echo a & wait; echo b",
            "false & echo $?; wait; echo $?",
            "false & wait $!; echo $?; sh -c 'exit 7' & wait $!; echo $?",
            "exit 3 & wait $!; echo $?; nosuch 2>/dev/null & wait $!; echo $?",
            "sh -c 'exit 3' & a=$!; sh -c 'exit 4' & b=$!; wait $b; echo $?; wait $a; echo $?",
            "sh -c 'exit 3' & a=$!; sh -c 'exit 4' & b=$!; wait $a $b; echo $?",
            "true && sh -c 'exit 5' & wait $!; echo $?; false || echo a & wait",
            "true | sh -c 'exit 6' & wait $!; echo $?",
            "x=1 & wait; args \"$x\"; cd sub & wait; ls a.txt",
            "echo a >f & wait; cat f; echo b | cat >g & wait; cat g",
            "sleep 30 & kill $!; wait $! 2>/dev/null; echo $?",
            "echo a & wait; echo b & wait",
            "wait; echo $?; wait 999999 2>/dev/null; echo $?",
            "true & p=$!; true & [ $p = $! ] || echo new; wait",
            "sh -c 'echo $$' >f & echo $! >g; wait; cmp f g; rm f g",
            "sh -c 'echo $$' >f & wait $!; echo $?; echo $$ >g; cmp -s f g || rm f g",
            "exit 2 && echo a & wait $!; echo $?",
            "cat & wait; echo $?",
            "true && cat & wait; echo b",
            "mkfifo p; echo a >p & cat p; wait; rm p",
            "sh -c 'exit 3' & true; true; wait $!; echo $?",
            ": <missing || echo a & wait; echo b",
        ],
    ),
    (
        "comments",
        &[
            "# only a comment",
            "echo a # b; echo c",
            "echo a#b # c\necho d",
            "echo a;# b\necho c;#",
            "echo '#a' \"#b\" \\#c $# # 'unclosed",
            "true &&# x\necho a\n#\n # y\n\t#z\necho b",
            "echo a # not continued \\\necho b",
        ],
    ),
    (
        "continuations",
        &[
            "ec\\\nho a\\\nb \\\n c",
            "echo \"a\\\nb\" 'c'; args 'a\\\nb'",
            "echo a \\\n&& echo b \\\n| cat",
            "echo a &\\\n& echo b",
            "echo a >\\\n> f; echo b >\\\nf; cat f",
            "x=1; xy=2; args $x\\\ny \"$x\\\ny\"; args $\\\nx",
            "x=1; args ${x\\\n}",
            "echo a 2\\\n>f; ls",
            "x=\\\n1; args $x",
            "echo a\\\n#b",
            "echo a \\\n# b\necho c",
            "\\\necho a\\\n",
            "echo a |\\\ncat; true &&\\\n\\\necho b",
            "args a\\\\\\\nb c; args a\\\\\nargs b",
            "args a$\\\n",
            "args a 2\\\n",
            "true &\\\n",
            "args \"a\\\\\\\nb\" 'a\\\\\\\nb'; >f\\\\\\\ng; ls",
            "true # a \\\nargs b #\\\\\\\nargs c",
        ],
    ),
    (
        "variables",
        &[
            "x=1; sh -c 'echo \"[$x]\"'; export x; sh -c 'echo \"[$x]\"'",
            "export x=1 y=2; sh -c 'echo $x$y'; x=3; sh -c 'echo $x$y'",
            "export x='a  b'; sh -c 'echo \"$x\"'; export y=\"$x\"; sh -c 'echo \"$y\"'",
            "export x; sh -c 'echo ${x-unset}'; x=1; sh -c 'echo ${x-unset}'",
            "x=1; unset x; args \"$x\"; export y=1; unset y; sh -c 'echo ${y-unset}'",
            "export x=1; unset x; x=2; sh -c 'echo ${x-unset}'",
            "x=1 y=2; unset x y; echo $?; args \"$x$y\"",
            "export x=; sh -c 'echo ${x-unset}'; export >/dev/null; echo $?",
            "export x=1; sh -c 'x=2'; args $x",
            "env -i /bin/echo a; unset PATH; echo b",
            "export x=a=b; sh -c 'echo $x'",
            "export X1=\"it's\"; export -p | grep X1 | wc -l",
            "x=1; unset -v x; echo $?; args \"$x\"",
            "PWD=/x; x=$PWD; args $x; OLDPWD=$PWD; args $OLDPWD",
        ],
    ),
    (
        "export with assignments",
        &[
            "v='x  y'; export a=$v b=\"$v\" c=$v$v; args \"$a\" \"$b\" \"$c\"",
            "HOME=/h; export a=~/z:~ b='~' c=x~; args $a $b $c",
            "export a=*; args \"$a\"; v='a=1 b=2'; export $v; args $a $b",
            "v='x y'; command export a=$v; args \"$a\"; x=1 export a=$v$x; args \"$a\"",
            "v='p q'; export a=$v >f; export a; args \"$a\"",
            "v='x y'; export a=$v | cat; export a=$v && sh -c 'echo \"$a\"'",
        ],
    ),
    (
        "IFS and PPID",
        &[
            "old=$IFS; IFS=:; x=a:b; args $x; IFS=$old; y='c d'; args $y",
            "args \"$IFS\"; sh -c 'echo \"$IFS\"' | wc -c; unset IFS; x='a b'; args $x",
            "[ \"$PPID\" -gt 1 ] && echo set; sh -c 'echo $PPID' >f; echo $$ | cmp - f; rm f",
        ],
    ),
    (
        "tilde",
        &[
            "args ~root ~root/x a~root '~root' ~\"root\" ~nosuchuser/x; x=~root:~root/a; args $x",
            "HOME=/h; args ~ ~/a ~/ '~' \"~\" \\~ a~ ~\"\" ~'/a' /~",
            "HOME=/h; x=~; y=~/a; z='~'; args $x $y $z",
            "HOME='/a b*'; args ~ ~/c",
            "HOME=/h; x=a; args ~$x ~/$x ~/\"a b\"",
            "HOME=/h; x=~/a:~/b:~:c~; args $x",
            "cat ~/x.txt; ls ~; cd ~/deep; ls ~/*.txt",
        ],
    ),
    (
        "eval, `.`, shift, command and umask",
        &[
            "eval 'echo a; x=1'; args $x; eval; echo $?; false; eval ''; echo $?",
            "false; eval 'echo $?'; eval 'false'; echo $?; eval echo 'a  b' '\"c  d\"'",
            "x='echo $y'; y=1; eval $x; eval \"$x\"; eval \"eval '$x'\"",
            "eval 'exit 3'; echo no",
            "eval 'echo a\necho b &&\necho c'; eval 'echo a |' ' cat'",
            "eval 'echo a' | cat; eval 'exit 4' | true; echo $?",
            "eval 'echo a )'; echo no",
            "printf 'echo in $x\\ny=2\\ncd sub\\n' >s; x=1; . ./s; args $y; ls",
            "printf 'false' >s; . ./s; echo $?; >s; . ./s; echo $?; printf 'exit 5' >s; . ./s; echo no",
            "printf 'echo a\\n. ./t\\necho c\\n' >s; echo 'echo b' >t; . ./s && . ./t",
            "printf 'echo a\\necho b |\\n' >s; . ./s; echo no",
            ". ./missing; echo no",
            "printf 'echo a' >sub/s; PATH=$PATH:$PWD/sub; . s",
            "args $1 $#; shift; args $1 $#; shift 2; args $1 $#; shift 0; args $#",
            "command echo a; command args b | cat; command command cd sub; pwd; command nosuch || echo c",
            "command -v cd; command -v args | wc -l; command -v nosuch || echo no; command; echo $?",
            "command . ./missing || echo fallback; command shift 50 || echo fallback",
            "x=1 command :; args \"$x\"; IFS=: command eval true; x=a:b; args $x; y=1 command echo a; args $y",
            "command -- echo a; command -- cd sub; ls; command : <missing || echo fallback",
            "command exit 3; echo no",
            "echo '. ./missing; echo no' >lib; command . ./lib || echo fallback; echo go",
            "command eval '. ./missing'; echo go; command eval ': <missing'; echo go; command shift x; echo go",
            "eval 'command . ./missing; echo in'; echo go; command eval 'exit 4'; echo no",
            "shift x; echo no",
            "command eval '! shift 50' || echo failed; ! command shift 50 && echo ok",
            "command -v args >f && echo found; command -v; echo $?; command -v -- cd; command -v --; echo $?; command --; echo $?",
            "echo 'echo here' >s; echo 'echo sub' >sub/s; PATH=:$PWD/sub:$PATH; . s",
            "x={a,b}; args $x {foo..bar} {}",
            "umask 077; >f; umask; umask 27; >g; mkdir h; umask; umask 0022 | cat; umask",
        ],
    ),
    (
        "empty commands and reserved words",
        &[
            "\n\n  \n\t\necho a",
            "   echo   a   b   ",
            "e=; $e; $e $e; echo $?",
            ">f\n>g\nls",
            "echo if then fi do done { } ! case esac",
            "'if'; echo $?; \\then; echo $?; \"fi\" a; echo $?",
        ],
    ),
];

/// Commands that read the standard input the shell was given, which holds
/// `INPUT`. Not run with the script itself on standard input: there dash has
/// already read ahead, so nothing is left for the command.
const READS_STDIN: &[&str] = &[
    "cat; echo $?; cat",
    "sh -c 'read x; echo $x'; echo -; cat",
    "sh -c 'read x; echo $x' && sh -c 'read x; echo $x' | cat; cat",
    "sh -c 'read x; echo $x' <a.txt; cat",
    "true; echo a; true | cat; cat",
    "cat - a.txt | wc -l; cat",
    "cat & wait; echo -; cat",
    "true && cat & wait; echo -; cat",
    "sort | sh -c 'read x; echo $x'; echo $?",
    "cat <&0; cat 3<&0 <&3",
    "x=1 sh -c 'read x; echo $x'; args \"$x\"",
    "cat <&- 2>/dev/null; cat",
];
const INPUT: &str = "3 first\n1 second\n2 third\n";

/// Commands killed by a signal. Not run with `-c`, where bash does not report
/// the signal on standard error.
const SIGNALS: &[&str] = &[
    "sh -c 'kill -TERM $$'; echo $?; sh -c 'kill -KILL $$'; echo $?",
    "sh -c 'kill -HUP $$'; echo $?; sh -c 'kill -USR1 $$'; echo $?",
    "sh -c 'kill -PIPE $$'; echo $?; sh -c 'kill -ALRM $$' || echo dead",
    "true | sh -c 'kill -TERM $$'; echo $?; sh -c 'kill -TERM $$' | true; echo $?",
    "! sh -c 'kill -TERM $$'; echo $?",
    "sh -c 'kill -TERM $$' && echo no",
];

/// Not run with `-c`, where the exit status depends on the version of bash.
const SYNTAX_ERRORS: &[&str] = &[
    "echo a\n;\necho b",
    "echo a\n| cat",
    "echo a\necho b | | cat",
    "echo a\n&& echo b",
    "echo a\necho b && ; echo c",
    "echo a\necho b ;; echo c",
    "echo a\necho b & ; echo c",
    "echo a\necho b >\necho c",
    "echo a\necho b > | cat",
    "echo a\necho 'b",
    "echo a\necho \"b\necho c",
    "echo a\necho b |",
    "echo a\necho b &&",
    "echo a\necho b |\\\n",
    "echo a\necho b ||\\\n\\\n",
    "echo a\necho b )",
    "echo a; echo b; |",
    "echo a\ntrue | ! true",
];

/// Deliberate differences, with the reason. They must really differ, so that
/// this list does not outlive them.
const DIFFERS: &[(&str, &str)] = &[
    (r"echo 'a\tb'", "POSIX leaves backslashes in `echo` open"),
    ("printf x >\u{e9}; args ?", "`?` matches a UTF-8 character"),
    ("CDPATH=$PWD/sub; cd deep; pwd", "CDPATH is not supported"),
    ("args $(echo a)", "no command substitution"),
    ("args `echo a`", "no command substitution"),
    ("args $((1 + 2))", "no arithmetic"),
    ("args ${x:-a}", "only `${name}` is supported"),
    ("x=ab; args ${#x}", "only `${name}` is supported"),
    ("(echo a)", "no subshells"),
    ("{ echo a; }", "no groups"),
    ("f() { echo a; }; f", "no functions"),
    ("if true; then echo a; fi", "no compound commands"),
    ("for x in a b; do echo $x; done", "no compound commands"),
    ("while false; do :; done; echo a", "no compound commands"),
    ("case a in a) echo b;; esac", "no compound commands"),
    ("cat <<E\na\nE", "no here-documents"),
    ("echo a 1<>f; cat f", "no `<>`"),
    ("exec echo a", "no `exec`"),
    ("set -- p q; args $1", "no `set`"),
    ("umask u=rwx,go=; echo a", "only octal masks"),
    ("args {a,b}", "refused, because bash would expand it"),
    ("args $'a'", "refused, because bash would read escapes"),
    (
        "echo a &>f; wait; cat f",
        "refused, because bash would redirect",
    ),
    ("read x <a.txt; args \"$x\"", "no `read`"),
    ("trap 'echo a' EXIT", "no `trap`"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// `sh -c SCRIPT`
    Flag,
    /// `sh FILE`
    File,
    /// `sh <FILE`
    Stdin,
}

#[derive(PartialEq)]
struct Outcome {
    /// The exit status, 128 plus a signal number, or `None` after a timeout.
    status: Option<i32>,
    stdout: Vec<u8>,
    has_stderr: bool,
    /// Everything in the directory afterwards, with type, mode and content.
    files: BTreeMap<PathBuf, (u32, Vec<u8>)>,
}

/// The directory one worker thread runs its scripts in. It is emptied and
/// filled again before every run, always at the same path, so that both shells
/// print the same `$PWD`.
struct Bench {
    root: PathBuf,
    path: String,
    _dir: tempfile::TempDir,
}

impl Bench {
    /// Must not run while another thread starts a process: the child could
    /// inherit an open file, and running that file would fail with ETXTBSY.
    fn new() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        for (name, mode, text) in [
            (
                "args",
                0o755,
                "#!/bin/sh\necho \"$#:\"\nprintf '<%s>\\n' \"$@\"\n",
            ),
            ("noshebang", 0o755, "echo \"$0 $# $2\"\nexit 6\n"),
            ("locked", 0o644, "echo no\n"),
        ] {
            fs::write(bin.join(name), text).unwrap();
            fs::set_permissions(bin.join(name), PermissionsExt::from_mode(mode)).unwrap();
        }
        Bench {
            path: format!("{}:/usr/bin:/bin", bin.display()),
            root,
            _dir: dir,
        }
    }

    fn fill(work: &Path) {
        let _ = fs::remove_dir_all(work);
        fs::create_dir_all(work.join("sub/deep")).unwrap();
        for (name, text) in [
            ("a.txt", "alpha\nbeta\ngamma\n"),
            ("b.txt", "one two\n"),
            ("sp ace.txt", "space\n"),
            (".hidden", "hidden\n"),
            ("[x]", "bracket\n"),
            ("sub/x.txt", "x\n"),
            ("sub/.dot", "dot\n"),
            ("sub/deep/z.txt", "z\n"),
            ("big", &"0123456789abcde\n".repeat(6000)), // more than a pipe holds
        ] {
            fs::write(work.join(name), text).unwrap();
        }
        symlink("sub", work.join("link")).unwrap();
        symlink("nowhere", work.join("dangling")).unwrap();
    }

    fn run(&self, shell: &Path, script: &str, mode: Mode, flight: &str) -> Outcome {
        let work = self.root.join("work");
        Bench::fill(&work);
        let file = |name: &str| self.root.join(name);
        let input = if mode == Mode::Stdin { script } else { INPUT };
        fs::write(file("input"), input).unwrap();
        fs::write(file("script"), script).unwrap();

        let mut cmd = Command::new(shell);
        cmd.arg0("sh"); // for `$0`, and so that bash acts as sh
        match mode {
            Mode::Flag => drop(cmd.arg("-c").arg(script).arg("name")),
            Mode::File => drop(cmd.arg(file("script"))),
            Mode::Stdin => {}
        }
        if mode != Mode::Stdin {
            cmd.args(["a b", "", "c", "*.txt", "5", "6", "", "8", "9", "ten  10"]);
        }
        let mut child = cmd
            .current_dir(&work)
            .env_clear()
            .env("PATH", &self.path)
            .env("HOME", work.join("sub"))
            .env("PWD", &work)
            .env("LC_ALL", "C")
            .env("PITOT_FLIGHT", flight)
            .stdin(File::open(file("input")).unwrap())
            .stdout(File::create(file("stdout")).unwrap())
            .stderr(File::create(file("stderr")).unwrap())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s.code().unwrap_or_else(|| 128 + s.signal().unwrap()));
            }
            if start.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let mut files = BTreeMap::new();
        list(&work, &mut files);
        Outcome {
            status,
            stdout: fs::read(file("stdout")).unwrap(),
            has_stderr: fs::metadata(file("stderr")).unwrap().len() > 0,
            files,
        }
    }

    /// Compares one script in both shells. Returns a description of the
    /// difference, if there is one.
    fn compare(&self, script: &str, modes: &[Mode], flight: &str) -> Option<String> {
        let mut report = String::new();
        for &mode in modes {
            let ours = self.run(&common::shell(), script, mode, flight);
            let theirs = self.run(reference(), script, mode, flight);
            if ours != theirs {
                report += &format!("  run as {mode:?}:\n");
                report += &format!("    pitot: {}\n", ours.describe(&theirs));
                report += &format!("    sh:    {}\n", theirs.describe(&ours));
            }
        }
        (!report.is_empty()).then_some(report)
    }
}

/// Collects the files under `dir`, without following symbolic links.
fn list(dir: &Path, files: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let content = if meta.is_dir() {
            list(&path, files);
            Vec::new()
        } else if meta.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            target.into_os_string().into_encoded_bytes()
        } else if meta.is_file() {
            fs::read(&path).unwrap()
        } else {
            Vec::new() // reading a FIFO would block
        };
        files.insert(path, (meta.mode(), content));
    }
}

impl Outcome {
    /// Shows the result, with only those files that `other` does not have too.
    fn describe(&self, other: &Outcome) -> String {
        let status = self
            .status
            .map_or("timed out".into(), |s| format!("status {s}"));
        let stderr = if self.has_stderr { "some" } else { "no" };
        let stdout = String::from_utf8_lossy(&self.stdout);
        let mut out = format!("{status}, {stderr} stderr, stdout {stdout:?}");
        for (path, file) in &self.files {
            if other.files.get(path) != Some(file) {
                let content = String::from_utf8_lossy(&file.1);
                out += &format!(", file {} {:o} {content:?}", path.display(), file.0);
            }
        }
        out
    }
}

/// Calls `f` on every item, on all processors, and returns the results.
fn in_parallel<T: Sync>(
    items: &[T],
    f: impl Fn(&Bench, &T) -> Option<String> + Sync,
) -> Vec<String> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let benches: Vec<Bench> = (0..threads).map(|_| Bench::new()).collect();
    let (next, results) = (AtomicUsize::new(0), Mutex::new(BTreeMap::new()));
    std::thread::scope(|s| {
        for bench in &benches {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    if let Some(result) = f(bench, item) {
                        results.lock().unwrap().insert(i, result);
                    }
                }
            });
        }
    });
    results.into_inner().unwrap().into_values().collect()
}

fn assert_same(flight: &str) {
    use Mode::{File, Flag, Stdin};
    let mut cases: Vec<(&str, &str, &[Mode])> = Vec::new();
    for (topic, scripts) in SAME {
        cases.extend(
            scripts
                .iter()
                .map(|s| (*topic, *s, &[Flag, File, Stdin][..])),
        );
    }
    cases.extend(
        READS_STDIN
            .iter()
            .map(|s| ("shared stdin", *s, &[Flag, File][..])),
    );
    cases.extend(
        SYNTAX_ERRORS
            .iter()
            .map(|s| ("syntax errors", *s, &[File, Stdin][..])),
    );
    cases.extend(SIGNALS.iter().map(|s| ("signals", *s, &[File, Stdin][..])));
    let failures = in_parallel(&cases, |bench, (topic, script, modes)| {
        let report = bench.compare(script, modes, flight)?;
        Some(format!("[{topic}]\n{script}\n{report}"))
    });
    assert!(
        failures.is_empty(),
        "{} of {} scripts differ with PITOT_FLIGHT={flight}:\n\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

#[test]
fn same_as_sh() {
    assert_same("off");
}

#[test]
fn same_as_sh_while_recording() {
    assert_same("on");
}

#[test]
fn documented_differences_still_differ() {
    let stale = in_parallel(DIFFERS, |bench, (script, reason)| {
        let same = bench.compare(script, &[Mode::Flag], "off").is_none();
        same.then(|| format!("{script}\n  listed as: {reason}"))
    });
    assert!(stale.is_empty(), "no longer differ:\n{}", stale.join("\n"));
}

/// POSIX: the shell must not read further than the command it runs, so that
/// the command can read the lines after it. dash does not manage this.
#[test]
fn commands_can_read_the_rest_of_the_script() {
    let out = common::sh("sh -c 'read x; echo \"<$x>\"'\nline one\necho a\ncat\nline two\n");
    assert_eq!(
        (out.stdout.as_str(), out.status),
        ("<line one>\na\nline two\n", 0)
    );
}
