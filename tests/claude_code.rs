//! A stand-in for the selected Claude Code executable. No real accounts, browsers, or model requests.
use freehand::util;
use serde_json::json;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const CLI: &str = r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
root = Path.home()
args = sys.argv[1:]
assert os.environ['CLAUDE_CONFIG_DIR'] == str(root / 'other profile')
assert 'ANTHROPIC_API_KEY' not in os.environ and 'ANTHROPIC_BASE_URL' not in os.environ
assert 'CLAUDE_CODE_OAUTH_TOKEN' not in os.environ
assert os.environ['CLAUDE_CODE_SAFE_MODE'] == '1'

def emit(**row):
    print(json.dumps(row), flush=True)

state = root / 'state'
if args == ['auth', 'status', '--json']:
    emit(loggedIn=state.exists(), authMethod=state.read_text() if state.exists() else '',
         apiProvider='firstParty', email='private-metadata')
    sys.exit(0 if state.exists() else 1)
if args == ['auth', 'login', '--claudeai']:
    assert not state.exists()
    print('private-browser-url')
    print('private-browser-url', file=sys.stderr)
    state.write_text('claude.ai')
    sys.exit()
assert args[0] == '-p' and '--no-session-persistence' in args and '--strict-mcp-config' in args
assert args[args.index('--tools')+1] == '' and args[args.index('--max-turns')+1] == '1'
assert 'sample task' not in ' '.join(args)
init = json.loads(input())
assert init['request']['subtype'] == 'initialize'
info = dict(account=dict(apiProvider='firstParty'), models=[dict(resolvedModel='claude-demo')])
if (root / 'wrong-account').exists():
    info['account']['apiKeySource'] = 'apiKeyHelper'
emit(type='control_response', response=dict(subtype='success', request_id=init['request_id'], response=info))
if not init['request']['sdkMcpServers']:
    sys.exit()
assert '--model' in args and '--system-prompt-file' in args
assert (Path.cwd().stat().st_mode & 0o077) == 0
user = json.loads(input())['message']
(root / 'last-dir').write_text(str(Path.cwd()))

def rpc(method, params):
    request = dict(subtype='mcp_message',server_name='freehand',message=dict(method=method,params=params,id=1))
    emit(type='control_request',request_id='test',request=request)
    return json.loads(input())['response']['response']['mcp_response']['result']

def event(kind, **fields):
    emit(type='stream_event', event=dict(type=kind, **fields))

assert [t['name'] for t in rpc('tools/list', {})['tools']] == ['bash']
event('message_start', message=dict(content=[],usage=dict(input_tokens=10),model='claude-demo'))
first = '--resume' not in args
if first:
    assert 'sample task' in str(user)
    cmd = dict(command='echo round-trip >> count && cat count')
    block = dict(type='tool_use', name='mcp__freehand__bash', id='one', input={})
    delta = dict(type='input_json_delta',partial_json=json.dumps(cmd))
else:
    path = Path(args[args.index('--resume')+1])
    rows = [json.loads(line) for line in path.read_text().splitlines()]
    assert all(b['parentUuid']==a['uuid'] for a,b in zip(rows,rows[1:]))
    assert 'sample task' in str(rows[0])
    assert rows[1]['message']['content'][0]['name']=='mcp__freehand__bash'
    result = rows[2]['message']['content'][0]
    assert result['tool_use_id']=='one' and 'round-trip' in result['content']
    block = dict(type='text',text='')
    delta = dict(type='text_delta',text='finished')
event('content_block_start',index=0,content_block=block)
event('content_block_delta',index=0,delta=delta)
event('content_block_stop',index=0)
if first:
    call_id = 'other' if (root / 'mismatch').exists() else 'one'
    rpc('tools/call',dict(name='bash',arguments=cmd,_meta={'claudecode/toolUseId':call_id}))
event('message_delta',delta=dict(stop_reason='tool_use' if first else 'end_turn'),usage=dict(output_tokens=4))
event('message_stop')
emit(type='result',subtype='error_max_turns' if first else 'success')
"#;

fn setup() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join("selected claude");
    fs::write(&exe, CLI).unwrap();
    fs::set_permissions(exe, Permissions::from_mode(0o700)).unwrap();
    tmp
}

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.env_clear()
        .env("HOME", root)
        .env("FREEHAND_HOME", root.join("home"))
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/bash")
        .env("ANTHROPIC_API_KEY", "unused")
        .env("ANTHROPIC_BASE_URL", "https://unused.invalid")
        .env("CLAUDE_CODE_OAUTH_TOKEN", "unused")
        .stdin(Stdio::null())
        .current_dir(root);
    cmd
}

fn login(root: &Path) -> Command {
    let mut cmd = cli(root);
    cmd.env("FREEHAND_CLAUDE_BIN", root.join("selected claude"))
        .env("CLAUDE_CONFIG_DIR", root.join("other profile"))
        .args(["login", "--provider", "claude-code", "--default"]);
    cmd
}

#[test]
fn link_only_pins_the_binary_and_profile_and_logout_does_not_sign_out_claude() {
    let tmp = setup();
    let root = tmp.path();
    let file = root.join("home/auth.json");
    let out = login(root).arg("--no-browser").output().unwrap();
    assert!(!out.status.success() && !file.exists() && !root.join("state").exists());
    let out = login(root).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private-"));
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let link = json!({"binary":root.join("selected claude"),"config_dir":root.join("other profile")});
    assert_eq!(util::read_json(&file).unwrap()["oauth"]["claude-code"], link);
    assert_eq!(util::read_json(&root.join("home/config.json")).unwrap()["auth"], "claude-code");
    let out = cli(root).args(["models", "--provider", "claude-code"]).output().unwrap();
    assert_eq!(out.stdout, b"claude-demo\n");
    assert!(!root.join("last-dir").exists());
    assert!(cli(root).args(["logout", "claude-code"]).output().unwrap().status.success());
    assert!(util::read_json(&file).unwrap()["oauth"]["claude-code"].is_null());
    assert_eq!(fs::read_to_string(root.join("state")).unwrap(), "claude.ai");
    assert!(!cli(root).args(["models", "--provider", "claude-code"]).output().unwrap().status.success());
}

#[test]
fn delegated_tool_runs_once_and_result_reaches_second_turn_through_private_history() {
    let tmp = setup();
    let root = tmp.path();
    fs::write(root.join("state"), "claude.ai").unwrap();
    assert!(login(root).arg("--no-browser").output().unwrap().status.success());
    let out = cli(root).args(["--provider", "claude-code", "-p", "sample task"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("finished"));
    assert_eq!(fs::read_to_string(root.join("count")).unwrap(), "round-trip\n");
    assert!(!Path::new(&fs::read_to_string(root.join("last-dir")).unwrap()).exists());
}

#[test]
fn no_fallback_or_tool_execution_if_the_account_changes_or_the_forwarded_id_is_wrong() {
    let tmp = setup();
    let root = tmp.path();
    let state = root.join("state");
    fs::write(&state, "api_key").unwrap();
    assert!(!login(root).output().unwrap().status.success());
    assert!(!root.join("home/auth.json").exists());
    fs::write(&state, "claude.ai").unwrap();
    assert!(login(root).arg("--no-browser").output().unwrap().status.success());
    fs::write(&state, "api_key").unwrap();
    assert!(!cli(root).arg("models").output().unwrap().status.success());
    fs::write(&state, "claude.ai").unwrap();
    for flag in ["wrong-account", "mismatch"] {
        fs::write(root.join(flag), "").unwrap();
        let out = cli(root).args(["-p", "sample task"]).output().unwrap();
        assert!(!out.status.success());
        assert!(!root.join("count").exists());
        assert_eq!(root.join("last-dir").exists(), flag == "mismatch");
        fs::remove_file(root.join(flag)).unwrap();
    }
}
