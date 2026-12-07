#!/usr/bin/env node
/*
 * fake ACP agent —— work-duo CLI 接入（方案 §6 S1 / §7.1）的测试素材。
 *
 * **它是数据文件，不是被测代码**：本仓不新建 integration test target（§6 S1 开工前置实测 ②），
 * 所以这个 `.mjs` 只放在 `src-tauri/tests/fixtures/` 里，由 `src-tauri/src/agent/cli/*.rs`
 * 的 `#[cfg(test)]` 用例用 `node <本文件>` 拉起来。请勿当作生产脚本、勿被 src/** 引用。
 *
 * 为什么要有它：本机只有一个真 CLI（qoderclicn）、只认一个协议版本，方案 §4.3b 的
 * v1/v2 分支与 §2 红线 7 的四条闸门在真机上**没法两档对照**。fixture 的作用就是把
 * "另一种版本形状"和"越界的反向请求"补出来。
 *
 * 用法：
 *   node fake_acp_agent.mjs --protocol-version=1|2 [--no-session]
 *   node fake_acp_agent.mjs --help        # 文本里带 acp 字样（给 §7.2 的探测用例用）
 *
 * 会话期行为由 `session/prompt` 首块正文驱动，格式：`SCENARIO||<场景名>||<可选参数>`。
 * 反向请求（fs/*、terminal/*、session/request_permission）的**应答原样**收进
 * prompt 响应的 `_meta.gate`，让 Rust 侧能断言"对端确实收到了拒绝而不是静默成功"——
 * 只看我方日志无法区分"拒了"和"根本没答"，这条是本批 D1 用例的判据基础。
 */

import process from 'node:process';

/* ------------------------- 启动参数 ------------------------- */

const argv = process.argv.slice(2);
const flag = (name, dflt) => {
  const hit = argv.find((a) => a.startsWith(`--${name}=`));
  return hit ? hit.slice(name.length + 3) : dflt;
};
const PROTOCOL = Number(flag('protocol-version', 2)) === 1 ? 1 : 2;

if (argv.includes('--help')) {
  // 三个形态都要有，§7.2 的探测用例按 "--acp" 字样判 help 命中。
  console.log('fake-acp-agent —— 一个把 acp 写进 help 的假 agent（测试素材）');
  console.log('flags: --acp (启用 ACP stdio 传输), --protocol-version=1|2');
  console.log('see https://agentclientprotocol.com/ for the protocol this stub speaks');
  process.exit(0);
}

/* ------------------------- 传输骨架 ------------------------- */

let outQueued = '';
function send(message) {
  // 每条报文单独一行；write 失败（对端已关管道）就安静退出，不抛未捕获异常。
  try {
    process.stdout.write(JSON.stringify(message) + '\n');
  } catch {
    process.exit(0);
  }
}
const isV1 = () => PROTOCOL === 1;

// agent 侧的 id 计数器：**数字与字符串交替**，用来端到端压 Rust 侧的混用 id 路径
// （§7.2 点名 T3 protocol.test.ts 测过 string/number 混用）。
let agentIdSeq = 0;
function nextAgentId() {
  agentIdSeq += 1;
  return agentIdSeq % 2 === 0 ? agentIdSeq : `a${agentIdSeq}`;
}

const pending = new Map(); // 我方发出的请求 id -> resolve
function request(method, params) {
  const id = nextAgentId();
  return new Promise((resolve) => {
    pending.set(id, resolve);
    send({ jsonrpc: '2.0', id, method, params });
  });
}
function notify(method, params) {
  send({ jsonrpc: '2.0', method, params });
}
function reply(id, result) {
  send({ jsonrpc: '2.0', id, result });
}
function replyError(id, code, message, data) {
  const err = { code, message };
  if (data !== undefined) err.data = data;
  send({ jsonrpc: '2.0', id, error: err });
}

/* ------------------------- 会话状态 ------------------------- */

let sessionId = 'fake-session-1';
let sessionCwd = process.cwd();
const gate = {}; // 反向请求的应答观测，随 prompt 响应回传
function observe(name, payload) {
  gate[name] = payload;
}
function describeResponse(resp, name) {
  // 把"被拒 / 成功"两种形态区分开：isError=false 就是宿主真的替我把事办了。
  if (resp && resp.error) {
    return {
      scenario: name,
      isError: true,
      code: resp.error.code,
      message: String(resp.error.message || ''),
      succeeded: false,
    };
  }
  return {
    scenario: name,
    isError: false,
    code: null,
    message: '',
    result: resp ? resp.result ?? null : null,
    succeeded: true,
  };
}

/* ------------------------- 反向请求观测 ------------------------- */

async function tryFsWrite(path) {
  const r = await request('fs/write_text_file', {
    sessionId,
    path,
    content: 'x',
  });
  observe('fs-write', describeResponse(r, 'fs/write_text_file'));
}

async function tryFsRead(name, path) {
  const r = await request('fs/read_text_file', { sessionId, path });
  observe(name, describeResponse(r, 'fs/read_text_file'));
  if (r && r.result && typeof r.result.content === 'string') {
    observe(name, { ...describeResponse(r, 'fs/read_text_file'), content: r.result.content });
  }
}

async function tryPermission(optionMeta) {
  const r = await request('session/request_permission', {
    sessionId,
    toolCall: {
      toolCallId: 'tc-exec-1',
      kind: 'execute',
      title: 'run in host terminal',
      status: 'pending',
    },
    options: [
      { optionId: 'allow_once', name: 'Allow once', kind: 'allow_once' },
      { optionId: 'allow_always', name: 'Allow always', kind: 'allow_always' },
      { optionId: 'reject_once', name: 'Reject', kind: 'reject_once' },
    ],
  });
  observe('permission', describeResponse(r, 'session/request_permission'));
  if (optionMeta && r && r.result) {
    observe('permissionOptionKind', (r.result.outcome || {}).optionId || null);
  }
  return r;
}

async function tryTerminalCreate(name, command, args, extra) {
  const params = { sessionId, command, args: args || [], ...(extra || {}) };
  const r = await request('terminal/create', params);
  observe(name, describeResponse(r, 'terminal/create'));
  return r && r.result ? r.result.terminalId : null;
}

async function tryTerminalRoundtrip(name, terminalId) {
  if (!terminalId) return;
  // 顺序要紧：先等退出再去取输出。反过来会在进程刚退、管道字节还在路上的瞬间拿到空串。
  const exit = await request('terminal/wait_for_exit', { sessionId, terminalId });
  const out = await request('terminal/output', { sessionId, terminalId });
  const release = await request('terminal/release', { sessionId, terminalId });
  observe(`${name}-exit`, describeResponse(exit, 'terminal/wait_for_exit'));
  observe(`${name}-output`, describeResponse(out, 'terminal/output'));
  observe(`${name}-release`, describeResponse(release, 'terminal/release'));
}

// 只发 permission、不等回答就把本轮收尾：用来验宿主确实把 permission 上抛而不是自己点头。
function sendPermissionWithoutWaiting() {
  const id = nextAgentId();
  send({
    jsonrpc: '2.0',
    id,
    method: 'session/request_permission',
    params: {
      sessionId,
      toolCall: { toolCallId: 'tc-exec-2', kind: 'execute', title: 'host terminal', status: 'pending' },
      options: [
        { optionId: 'allow_once', name: 'Allow once', kind: 'allow_once' },
        { optionId: 'allow_always', name: 'Allow always', kind: 'allow_always' },
        { optionId: 'reject_once', name: 'Reject', kind: 'reject_once' },
      ],
    },
  });
  observe('permissionSent', { isError: false, result: { id } });
}

/* ------------------------- 场景表 ------------------------- */

const scenarios = {
  // 流式：正文 / 思考 / 工具卡 / 计划 / 用量，最后给终态。
  async stream() {
    notify('session/update', {
      sessionId,
      update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'he' } },
    });
    notify('session/update', {
      sessionId,
      update: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'thinking' } },
    });
    notify('session/update', {
      sessionId,
      update: {
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'llo' },
      },
    });
    notify('session/update', {
      sessionId,
      update: {
        sessionUpdate: 'tool_call',
        toolCallId: 'tc-1',
        kind: 'read',
        title: 'read file',
        status: 'pending',
        content: [],
      },
    });
    notify('session/update', {
      sessionId,
      update: {
        sessionUpdate: 'tool_call_update',
        toolCallId: 'tc-1',
        status: 'completed',
        content: [{ type: 'content', content: { type: 'text', text: 'file body' } }],
      },
    });
    notify('session/update', {
      sessionId,
      update: {
        sessionUpdate: 'plan',
        entries: [{ content: 'step one', status: 'pending', priority: 'medium' }],
      },
    });
    notify('session/update', {
      sessionId,
      update: { sessionUpdate: 'usage_update', used: 1234, size: 200000, cost: { amount: 0.01, currency: 'USD' } },
    });
    return { stopReason: 'end_turn' };
  },

  // 闸门②：硬发 fs/write_text_file（能力位没广告，宿主必须拒且不能静默成功）。
  async 'fs-write'() {
    await tryFsWrite(`${sessionCwd}/should-not-be-written.txt`);
    return { stopReason: 'end_turn' };
  },

  // 闸门④三档：cwd 内（应准）/ .. 上跳（应拒）/ 绝对路径越界（应拒）。
  async 'fs-read-ok'() {
    await tryFsRead('fs-read-ok', `${sessionCwd}/inside.txt`);
    return { stopReason: 'end_turn' };
  },
  async 'fs-read-dotdot'() {
    await tryFsRead('fs-read-dotdot', `${sessionCwd}/../outside.txt`);
    return { stopReason: 'end_turn' };
  },
  async 'fs-read-abs'() {
    await tryFsRead('fs-read-abs', scenarioArg);
    return { stopReason: 'end_turn' };
  },

  // 闸门③负档：没有任何 permission 就 create → 必须拒。
  async 'terminal-deny'() {
    await tryTerminalCreate('terminal-deny', 'node', ['-e', 'console.log("nope")']);
    return { stopReason: 'end_turn' };
  },

  // 闸门③正档（两档对照的"准"侧）：先获批，再 create / output / wait_for_exit / release。
  async 'terminal-allow'() {
    await tryPermission(true);
    const id = await tryTerminalCreate(
      'terminal-allow',
      process.execPath,
      ['-e', 'console.log("term-out");process.exit(0)'],
    );
    await tryTerminalRoundtrip('terminal-allow', id);
    return { stopReason: 'end_turn' };
  },

  // "批准只覆盖本次"：一次获批 → 连发两次 create → 第二次必须拒。
  async 'terminal-once-only'() {
    await tryPermission(true);
    const first = await tryTerminalCreate(
      'terminal-once-first',
      process.execPath,
      ['-e', 'console.log("first")'],
    );
    await tryTerminalCreate('terminal-once-second', 'node', ['-e', 'console.log("second")']);
    await tryTerminalRoundtrip('terminal-once-first', first);
    return { stopReason: 'end_turn' };
  },

  // allow_always 不等于白名单：选 always 之后第二次 create 照样要拒（§10-D1 第②点）。
  async 'terminal-always'() {
    await tryPermission(true);
    const first = await tryTerminalCreate('terminal-always-first', process.execPath, [
      '-e',
      'console.log("a1")',
    ]);
    await tryTerminalCreate('terminal-always-second', 'node', ['-e', 'console.log("a2")']);
    await tryTerminalRoundtrip('terminal-always-first', first);
    return { stopReason: 'end_turn' };
  },

  // permission 上抛路径：发了卡但不等答案（宿主必须把它转给审批卡，而不是自己点头）。
  async 'permission-escalate'() {
    sendPermissionWithoutWaiting();
    return { stopReason: 'end_turn' };
  },

  // 未知反向请求：宿主必须回 -32601，不能挂住 agent。
  async 'unknown-request'() {
    const r = await request('_test/not_a_real_method', { sessionId });
    observe('unknown-request', describeResponse(r, '_test/not_a_real_method'));
    return { stopReason: 'end_turn' };
  },

  // v2 的 stopReason 是开放串、v1 是封闭五态（§4.3 订正）——表外值由 Rust 侧分版本判定。
  async 'stop-reason-unknown'() {
    return { stopReason: 'max_loops_exceeded_by_future_spec' };
  },

  // 通知序：先一条通知、再应答、应答之后再一条通知（Rust 侧断言"通知先于后续响应被应用"）。
  async 'notify-order'() {
    notify('session/update', {
      sessionId,
      update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'before' } },
    });
    return { stopReason: 'end_turn', _order: 'answered' };
  },

  // 粘包现证：一条"行"里塞两条报文（不合规 agent 的真实形态），宿主必须切开。
  async sticky() {
    outQueued +=
      JSON.stringify({
        jsonrpc: '2.0',
        method: 'session/update',
        params: {
          sessionId,
          update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'A' } },
        },
      }) +
      JSON.stringify({
        jsonrpc: '2.0',
        method: 'session/update',
        params: {
          sessionId,
          update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'B' } },
        },
      });
    process.stdout.write(outQueued + '\n');
    outQueued = '';
    return { stopReason: 'end_turn' };
  },

  // 畸形报文：一行非 JSON、一行是 JSON 数组、一行缺 id 的响应；之后仍要能正常应答。
  async malformed() {
    process.stdout.write('this is not json at all\n');
    process.stdout.write('[1,2,3]\n');
    process.stdout.write('{"jsonrpc":"2.0","result":{"orphan":true}}\n');
    return { stopReason: 'end_turn' };
  },

  // 崩溃：不应答，直接以非 0 退出（§7.1「进程崩溃后错误路径」）。
  async crash() {
    process.stderr.write('fake agent crashing\n');
    // 同样要等 flush：崩溃诊断是这条用例的断言物之一。
    exitAfterFlush(7);
    // 永不返回：这一轮**就是没有应答**，宿主要靠 stdout EOF 而不是超时发现它挂了。
    return new Promise(() => {});
  },
};

/* ------------------------- 方法表 ------------------------- */

const agentCapabilities = isV1()
  ? {
      // v1 形状：loadSession 是顶层布尔（schema-v1.gen.ts:6398）。
      loadSession: true,
      promptCapabilities: { image: false, embeddedContext: true },
      sessionCapabilities: {},
    }
  : {
      // v2 形状：loadSession 不在 v2 会话续接路径上，能力收进 sessionCapabilities
      // （schema.gen.ts，且 §4.3「v2 删 session/load 改 replayFrom」）。
      loadSession: false,
      promptCapabilities: { image: false, embeddedContext: true },
      sessionCapabilities: { resume: {}, close: {}, delete: {}, list: {}, fork: {} },
    };

const methods = {
  async initialize(params) {
    if (typeof params.protocolVersion !== 'number') {
      // 与真机一致：protocolVersion 传字符串就报 Invalid params（方案 §4.1 第三条实测）。
      throw { code: -32602, message: 'protocolVersion must be a number' };
    }
    return {
      protocolVersion: PROTOCOL,
      agentCapabilities,
      authMethods: [
        {
          id: 'fake-login',
          name: 'Fake login',
          description: '本 fixture 的假授权方法，不对应任何真实登录',
        },
      ],
      agentInfo: { name: 'fake-acp-agent', title: 'WorkDuo test fixture', version: '0.0.1' },
      // 对端视角的能力回显：闸门①的"真发出去了什么"以此为准，不只看我方组装的报文。
      _meta: { receivedInitializeParams: params, protocolBuiltFor: PROTOCOL },
    };
  },

  async authenticate(params) {
    requireV1('authenticate');
    return { _meta: { methodId: params.methodId } };
  },
  async 'auth/login'(params) {
    requireV2('auth/login');
    return { _meta: { methodId: params.methodId } };
  },

  async 'session/new'(params) {
    if (params.cwd) sessionCwd = params.cwd;
    if (params.replayFrom !== undefined) {
      requireV2('replayFrom');
      observe('replayFrom-echoed', { isError: false, value: params.replayFrom });
    }
    sessionId = params.sessionId || 'fake-session-1';
    return {
      sessionId,
      configOptions: [
        {
          id: 'model',
          name: 'Model',
          category: 'model',
          type: 'select',
          currentValue: 'fake-model-1',
          options: [
            { value: 'fake-model-1', name: 'Fake Model 1' },
            { value: 'fake-model-2', name: 'Fake Model 2' },
          ],
        },
        {
          id: 'mode',
          name: 'Mode',
          category: 'mode',
          type: 'select',
          currentValue: 'default',
          options: [
            { value: 'default', name: 'Default' },
            { value: 'plan', name: 'Plan' },
          ],
        },
      ],
    };
  },

  async 'session/load'(params) {
    // §4.3：session/load 只在 v1/compat 层存在，v2 上它就是个不存在的方法。
    requireV1('session/load');
    if (params.sessionId) sessionId = params.sessionId;
    return { _meta: { loaded: sessionId } };
  },
  async 'session/resume'(params) {
    requireV2('session/resume');
    if (params.sessionId) sessionId = params.sessionId;
    return { _meta: { resumed: sessionId } };
  },
  async 'session/set_config_option'(params) {
    // v1/v2 都有这个方法（§4.3 订正后的正解）。
    return { _meta: { configId: params.configId, value: params.value } };
  },
  async 'session/set_mode'(params) {
    requireV1('session/set_mode');
    return { _meta: { modeId: params.modeId } };
  },
  async 'session/set_model'(params) {
    requireV1('session/set_model');
    return { _meta: { modelId: params.modelId } };
  },
  async 'session/close'(params) {
    closedSessions.add(params.sessionId || sessionId);
    return {};
  },
  async 'session/delete'(params) {
    // v1 侧没广告 delete → 不该被调用；被调了就报不存在，好让 Rust 的 delete 用例真红。
    if (isV1()) throw { code: -32601, message: 'session/delete is not advertised' };
    deletedSessions.add(params.sessionId || sessionId);
    return {};
  },

  async 'session/prompt'(params) {
    const text = (params.prompt || [])
      .map((b) => (b && b.type === 'text' ? b.text : ''))
      .join('');
    const [kind, name, arg] = text.startsWith('SCENARIO')
      ? text.split('||')
      : ['TEXT', '', ''];
    if (kind === 'SCENARIO') {
      const fn = scenarios[name];
      scenarioArg = arg || '';
      if (!fn) throw { code: -32602, message: `unknown scenario: ${name}` };
      const result = (await fn()) || { stopReason: 'end_turn' };
      delete result._order;
      result._meta = { gate, agentProtocol: PROTOCOL, closed: [...closedSessions], deleted: [...deletedSessions] };
      return result;
    }
    notify('session/update', {
      sessionId,
      update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: `echo:${text}` } },
    });
    return { stopReason: 'end_turn', _meta: { gate } };
  },
};

const closedSessions = new Set();
const deletedSessions = new Set();
let scenarioArg = '';

function requireV1(name) {
  if (!isV1()) throw { code: -32601, message: `${name} is a v1-only method` };
}
function requireV2(name) {
  if (isV1()) throw { code: -32601, message: `${name} is a v2-only method` };
}

/* ------------------------- 入站分发 ------------------------- */

async function dispatch(message) {
  if (!message || typeof message !== 'object') {
    observe('decode', { note: 'fixture 收到非对象报文' });
    return;
  }
  if (message.method && message.id !== undefined && message.id !== null) {
    const fn = methods[message.method];
    if (!fn) {
      replyError(message.id, -32601, `method not found: ${message.method}`);
      return;
    }
    try {
      reply(message.id, await fn(message.params || {}));
    } catch (err) {
      if (err && typeof err.code === 'number') replyError(message.id, err.code, err.message);
      else replyError(message.id, -32603, String((err && err.message) || err));
    }
    return;
  }
  if (message.method) {
    // 通知：目前只认 session/cancel。
    if (message.method === 'session/cancel') {
      observe('cancelled', { isError: false, sessionId: (message.params || {}).sessionId });
    }
    return;
  }
  if (message.id !== undefined && pending.has(message.id)) {
    const resolve = pending.get(message.id);
    pending.delete(message.id);
    resolve(message);
  }
}

let buffer = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => {
  buffer += chunk;
  let idx;
  while ((idx = buffer.indexOf('\n')) >= 0) {
    const line = buffer.slice(0, idx).replace(/\r$/, '');
    buffer = buffer.slice(idx + 1);
    if (!line.trim()) continue;
    let parsed;
    try {
      parsed = JSON.parse(line);
    } catch {
      continue; // 宿主发来的畸形行：忽略，不崩
    }
    // **必须并发分发，不能串行 await**。场景里 agent 会发反向请求并等宿主应答，
    // 而那个应答就是 stdin 上的下一条消息：串行队列会让"等应答"堵住"收应答"，自锁。
    // 真实 agent 都是并发处理入站的，这里刻意对齐（12-07 踩过：串行分发时四个 D1 端到端
    // 用例全部 30s 超时，看上去像宿主没答，其实是 fixture 自己没在读）。
    Promise.resolve()
      .then(() => dispatch(parsed))
      .catch((err) => process.stderr.write(`dispatch failed: ${err && err.message}\n`));
  }
});

// 宿主全运行期持有 stdin（方案 §6 S1 第 4 条）。stdin 一旦 EOF = 宿主关管道 = 会话结束；
// Rust 侧据此断言"正常请求之后管道还没被关"（Qoder CLI 的实测语义是 EOF 即关停 ThreadManager）。
function exitAfterFlush(code) {
  // Node 对管道是**异步写**：write() 之后立刻 process.exit() 会把还在缓冲里的字节丢掉。
  // fixture 的收尾通知（stdin_eof）与崩溃诊断正是靠这几个字节做断言的，丢了就用例假绿/假红。
  let done = false;
  const bye = () => {
    if (done) return;
    done = true;
    process.exit(code);
  };
  try {
    process.stdout.write('', bye);
  } catch {
    bye();
  }
  setTimeout(bye, 300);
}

process.stdin.on('end', () => {
  try {
    notify('_test/stdin_eof', {});
  } catch {
    /* 管道已断，写不动就算了 */
  }
  exitAfterFlush(0);
});

/* 入站分发是并发的（见上），但每个场景内部的请求顺序仍然严格按代码写下的次序。 */

process.on('uncaughtException', (err) => {
  process.stderr.write(`uncaught: ${err && err.message}\n`);
});
