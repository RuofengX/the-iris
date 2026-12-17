//! 二进制层面的行为：`-c`、脚本、非 TTY、管道、登录壳与 AI 一次性入口。
//!
//! 全部不联网、不读机器上的配置：每个用例都清空环境变量（配置只从环境变量读，
//! 清空后就是默认值），并给一个临时的 `HOME`。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// 一个临时的空家目录，用一次就删掉。
struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from("/tmp").join(format!(
            "irish-it-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 跑一次 irish：干净环境、临时家目录、stdin 可选。
fn irish(home: &Home, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_irish"));
    command.args(args);
    command.current_dir(home.path());
    command.env_clear();
    command.env("HOME", home.path());
    command.env("XDG_CONFIG_HOME", home.path().join("cfg"));
    command.env("PATH", std::env::var("PATH").unwrap_or_default());
    command.env("USER", "irish-test");
    command.env("TERM", "dumb");
    // 别让宿主机器上真存在的默认套接字影响用例：指到一个不存在的路径。
    command.env(
        "IRIS_IRISH__A2A__SOCKET",
        "/nonexistent/irish-test-infer.sock",
    );
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = command.spawn().expect("启动 irish");
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().expect("等 irish 退出")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

#[test]
fn 减_c_跑命令并带出退出码() {
    let home = Home::new("dash-c");

    let out = irish(&home, &["-c", "echo 你好"], None);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "你好\n");

    let out = irish(&home, &["-c", "exit 7"], None);
    assert_eq!(code(&out), 7);

    let out = irish(&home, &["-c", "false"], None);
    assert_eq!(code(&out), 1);
}

#[test]
fn 减_c_的位置参数是_0_与_1() {
    let home = Home::new("dash-c-args");

    let out = irish(&home, &["-c", "echo $0 $1 $#", "名字", "参数"], None);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "名字 参数 1\n");

    // 没给位置名字时 `$0` 是启动时的名字。
    let out = irish(&home, &["-c", "echo $0"], None);
    assert_eq!(code(&out), 0);
    assert!(
        stdout(&out).trim().ends_with("irish"),
        "实际: {}",
        stdout(&out)
    );
}

#[test]
fn 减_c_下管道重定向与展开都工作() {
    let home = Home::new("dash-c-pipe");

    let out = irish(&home, &["-c", "printf 'b\\na\\n' | sort"], None);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "a\nb\n");

    let out = irish(
        &home,
        &["-c", "echo 写进文件 > 输出.txt; cat 输出.txt"],
        None,
    );
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "写进文件\n");
    assert!(
        home.path().join("输出.txt").exists(),
        "重定向应在当前工作目录生成文件"
    );

    let out = irish(&home, &["-c", "echo $((1+2)) 算出来"], None);
    assert_eq!(stdout(&out), "3 算出来\n");
}

#[test]
fn 非_tty_读标准输入并保留退出码() {
    let home = Home::new("stdin");

    let out = irish(&home, &[], Some("echo 从管道来\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "从管道来\n");

    let out = irish(&home, &[], Some("echo 第一句\nexit 5\n"));
    assert_eq!(code(&out), 5);
    assert_eq!(stdout(&out), "第一句\n");

    let out = irish(&home, &[], Some("false\n"));
    assert_eq!(code(&out), 1);

    // `-s` 同样是读标准输入。
    let out = irish(&home, &["-s", "一", "二"], Some("echo $1 $2\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "一 二\n");
}

#[test]
fn 非_tty_管道里的行首冒号仍当_shell_内建() {
    let home = Home::new("stdin-colon");

    // 非交互路径不解析 AI 前缀：`: 问题` 仍是 shell 内建 `:`，不连 infer。
    let out = irish(&home, &[], Some(": 问题\necho after\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "after\n");
    assert!(
        !stderr(&out).contains("IRIS_IRISH__A2A__SOCKET"),
        "不应尝试走 AI：{}",
        stderr(&out)
    );
}

#[test]
fn 非_tty_下命令与命令的输入共用标准输入() {
    let home = Home::new("stdin-shared");

    // 外部命令读走剩下的输入，不会被当成下一条 shell 命令。
    let out = irish(&home, &[], Some("cat\nhello-from-stdin\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "hello-from-stdin\n");
    assert!(
        !stderr(&out).contains("hello-from-stdin"),
        "剩下的输入不该被当成命令：{}",
        stderr(&out)
    );

    // 内建 `read` 也从同一个标准输入读一行。
    let out = irish(&home, &[], Some("read x\nhello\necho got=$x\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "got=hello\n");

    // 读完之后还能接着执行后面的命令。
    let out = irish(&home, &[], Some("read x\n一行字\ncat\n剩下的\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "剩下的\n");
}

#[test]
fn 非_tty_下多行输入算作同一条命令() {
    let home = Home::new("stdin-multiline");

    let out = irish(
        &home,
        &[],
        Some("for i in 1 2; do\necho line-$i\ndone\necho 结束\n"),
    );
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "line-1\nline-2\n结束\n");

    // here-document 的内容是数据，不是命令。
    let out = irish(&home, &[], Some("cat <<EOF\n第一行\n第二行\nEOF\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "第一行\n第二行\n");

    // 行尾反斜杠续行。
    let out = irish(&home, &[], Some("echo 甲\\\n乙\n"));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "甲乙\n");
}

#[test]
fn 非交互不解析_ai_前缀() {
    let home = Home::new("no-ai");

    // `! echo hi` 仍是 shell 的取反：先打印 hi，再返回 1。
    let out = irish(&home, &["-c", "! echo hi"], None);
    assert_eq!(code(&out), 1);
    assert_eq!(stdout(&out), "hi\n");

    // 行首冒号在非交互下仍是 shell 内建 `:`，不当成 AI 问题。
    let out = irish(&home, &["-c", ": 问题"], None);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).is_empty());

    // 管道里的 `!` 也不是 AI。
    let out = irish(&home, &[], Some("! false\n"));
    assert_eq!(code(&out), 0, "取反之后成功");

    // `!!`、`!foo` 是普通命令名，找不到就 127。
    let out = irish(&home, &["-c", "!!"], None);
    assert_eq!(code(&out), 127);
    let out = irish(&home, &["-c", "!foo"], None);
    assert_eq!(code(&out), 127);

    // `~` 展开成家目录，不是 AI。
    let out = irish(&home, &["-c", "echo ~"], None);
    assert_eq!(code(&out), 0);
    assert_eq!(stdout(&out).trim(), home.path().to_string_lossy());
}

#[test]
fn 脚本文件执行并把参数与退出码交出去() {
    let home = Home::new("script");
    let script = home.write("演示.sh", "echo 脚本-$1-$2\nexit 3\n");
    let path = script.to_string_lossy().into_owned();

    let out = irish(&home, &[&path, "甲", "乙"], None);
    assert_eq!(code(&out), 3, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "脚本-甲-乙\n");

    // 脚本位置参数是 `$1`、`$2`，`$0` 是脚本自己的名字。
    let script = home.write("参数.sh", "echo $0 $1\n");
    let path = script.to_string_lossy().into_owned();
    let out = irish(&home, &[&path, "只一个"], None);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("只一个"), "实际: {}", stdout(&out));
}

#[test]
fn 找不到脚本返回_127() {
    let home = Home::new("missing-script");
    let out = irish(&home, &["/肯定不存在的脚本.sh"], None);
    assert_eq!(code(&out), 127);
    assert!(!stderr(&out).is_empty(), "应该说明原因");
}

#[test]
fn 登录壳读_profile_普通壳不读() {
    let home = Home::new("login");
    home.write(".bash_profile", "export IRISH_LOGIN_TEST=yes\n");

    let out = irish(&home, &["-l", "-c", "echo [$IRISH_LOGIN_TEST]"], None);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "[yes]\n");

    let out = irish(&home, &["-lc", "echo [$IRISH_LOGIN_TEST]"], None);
    assert_eq!(stdout(&out), "[yes]\n");

    let out = irish(&home, &["--login", "-c", "echo [$IRISH_LOGIN_TEST]"], None);
    assert_eq!(stdout(&out), "[yes]\n");

    // 不是登录壳就不读 profile。
    let out = irish(&home, &["-c", "echo [$IRISH_LOGIN_TEST]"], None);
    assert_eq!(stdout(&out), "[]\n");
}

#[cfg(unix)]
#[test]
fn 启动名以横线开头就是登录壳() {
    use std::os::unix::process::CommandExt;

    let home = Home::new("login-argv0");
    home.write(".bash_profile", "export IRISH_LOGIN_TEST=yes\n");

    let mut command = Command::new(env!("CARGO_BIN_EXE_irish"));
    command.arg0("-irish");
    command.args(["-c", "echo [$IRISH_LOGIN_TEST]"]);
    command.env_clear();
    command.env("HOME", home.path());
    command.env("XDG_CONFIG_HOME", home.path().join("cfg"));
    command.env("PATH", std::env::var("PATH").unwrap_or_default());
    command.env("USER", "irish-test");
    command.stdin(Stdio::null());
    let out = command.output().expect("启动 irish");
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "[yes]\n");
}

#[test]
fn 写错选项或没给值时报错() {
    let home = Home::new("bad-args");

    let out = irish(&home, &["--nope"], None);
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("不认识的选项"),
        "实际: {}",
        stderr(&out)
    );

    let out = irish(&home, &["-c"], None);
    assert_eq!(code(&out), 2);

    let out = irish(&home, &["-p"], None);
    assert_eq!(code(&out), 2);

    let out = irish(&home, &["--local"], None);
    assert_eq!(code(&out), 2);
}

#[test]
fn 版本与用法() {
    let home = Home::new("help");

    let out = irish(&home, &["--version"], None);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).starts_with("irish "), "实际: {}", stdout(&out));

    let out = irish(&home, &["--help"], None);
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    for expect in [": 问题", ":: 问题", "-c", "-p"] {
        assert!(text.contains(expect), "用法里应有 {expect}：{text}");
    }
    assert!(!text.contains("irish mcp"), "已移除 mcp 子命令：{text}");
}

#[test]
fn 一次问_ai_没配地址时报错退出() {
    let home = Home::new("ask-missing");

    let out = irish(&home, &["-p", "看下磁盘"], None);
    assert_eq!(code(&out), 1);
    let text = stderr(&out);
    assert!(text.contains("IRIS_IRISH__A2A__SOCKET"), "实际: {text}");
    assert!(stdout(&out).is_empty(), "出错不应该往标准输出写东西");

    let out = irish(&home, &["--local", "-p", "本机的事"], None);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("IRIS_IRISH__A2A__SOCKET"),
        "实际: {}",
        stderr(&out)
    );
}

#[test]
fn mcp_不再是子命令而按脚本处理() {
    let home = Home::new("mcp-script");
    let out = irish(&home, &["mcp", "--socket", "/nonexistent/x.sock"], None);
    assert_eq!(
        code(&out),
        127,
        "应尝试当脚本执行并报找不到：{}",
        stderr(&out)
    );
}
