// 自动更新对账：tauri.conf.json 的 updater 配置 ↔ Rust 插件注册 ↔ capabilities ↔ 发布覆盖配置 ↔ release.yml。
//
// 为什么要有这条（WHY）：updater 的五个落点分散在五个文件里，任何一处被改动都**不会**让构建失败，
// 只会让用户端永远收不到更新——而"收不到更新"在开发机上完全不可见（开发机版本就是最新版）。
// 尤其 pubkey：复制粘贴截断一个字符，Tauri 照样打包成功，客户端才报签名校验失败。
// 所以这里把 pubkey 真解码一次，而不是只看它非空。
//
// 用法：
//   node scripts/check_updater.mjs
//   node scripts/check_updater.mjs --verify-sig <文件.sig>
//     用一次真实签名证明「配置里的 pubkey」与「GitHub Secrets 里那把私钥」成对：
//     私钥带口令，脚本不能自己解；由人在本机执行
//       echo probe > %TEMP%\upd_probe.txt
//       npx tauri signer sign -f %USERPROFILE%\.tauri\workduoagent.key %TEMP%\upd_probe.txt
//     再把生成的 .sig 路径传进来。签名块里的 keyid 是公开信息，比对即可判定。
import fs from 'node:fs'
import path from 'node:path'

const ROOT = path.resolve(import.meta.dirname, '..')
const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8')

const errs = []
const warns = []
const fail = (m) => errs.push(m)
const warn = (m) => warns.push(m)

const conf = JSON.parse(read('src-tauri/tauri.conf.json'))
const updater = conf?.plugins?.updater

/**
 * Tauri 的 key 串与 .sig 文件都是「外层一行 base64 包着 minisign 明文」，
 * 明文里的裸块行前缀不同：公钥 `RW`（42 字节）、签名 `RU`（74 字节）。
 */
const innerFromWrapped = (b64Text, prefix) => {
  const lines = Buffer.from(String(b64Text).trim(), 'base64').toString('utf8').split(/\r?\n/)
  const body = lines.find((l) => l.startsWith(prefix))
  return body ? Buffer.from(body, 'base64') : null
}
const keyidOf = (raw) => raw.subarray(2, 10).reverse().toString('hex').toUpperCase()

// —— 0. 可选：拿签名块验 pubkey 与私钥是否成对 —— //
const sigArg = (() => {
  const i = process.argv.indexOf('--verify-sig')
  return i >= 0 ? process.argv[i + 1] : undefined
})()
if (sigArg) {
  const sigRaw = innerFromWrapped(fs.readFileSync(sigArg, 'utf8'), 'RU')
  const pkRaw = innerFromWrapped(updater?.pubkey ?? '', 'RW')
  if (!sigRaw) fail(`--verify-sig 里找不到 RU 开头的签名行（不是 tauri signer 产出的 .sig？）：${sigArg}`)
  else if (sigRaw.length !== 74) fail(`签名裸块 ${sigRaw.length} 字节，应为 74（2 算法 + 8 keyid + 64 签名）`)
  else if (!['Ed', 'ED'].includes(sigRaw.subarray(0, 2).toString('utf8'))) {
    // 实测：公钥裸块算法段是 "Ed"，tauri signer 产出的签名裸块是 "ED"（带 file 哈希的 EdDSA 变体）
    fail(`签名算法段是 "${sigRaw.subarray(0, 2).toString('utf8')}"，预期 Ed / ED 之一`)
  }
  else if (!pkRaw) fail('tauri.conf.json 的 plugins.updater.pubkey 解析失败，无从比对')
  else {
    const sigKeyid = keyidOf(sigRaw)
    const pkKeyid = keyidOf(pkRaw)
    console.log(`签名 keyid=${sigKeyid} | 配置 pubkey keyid=${pkKeyid}`)
    if (sigKeyid !== pkKeyid) {
      fail(
        `公钥与私钥不成对：私钥签出的 keyid 是 ${sigKeyid}，配置里写的是 ${pkKeyid}。` +
          '客户端会全员报签名校验失败——要么改配置里的 pubkey，要么换 GitHub Secrets 里的私钥',
      )
    } else {
      console.log('✅ 配置里的 pubkey 与那把私钥成对，客户端能验过签名')
    }
  }
  for (const e of errs) console.log(`❌ ${e}`)
  process.exit(errs.length ? 1 : 0)
}

// —— 1. pubkey：真解码校验 —— //
const pk = updater?.pubkey
if (!pk) {
  fail('tauri.conf.json 缺 plugins.updater.pubkey（客户端无法校验更新包签名）')
} else {
  const raw = innerFromWrapped(pk, 'RW')
  const outerFirst = Buffer.from(pk, 'base64').toString('utf8').split(/\r?\n/)[0]
  if (!/^untrusted comment:/.test(outerFirst ?? '')) {
    fail('plugins.updater.pubkey 外层不是 minisign 的 untrusted comment 结构（多半是复制时被截断或换行丢了）')
  } else if (!raw) {
    fail('plugins.updater.pubkey 内层找不到 RW 开头的公钥行')
  } else if (raw.length !== 42) {
    fail(`plugins.updater.pubkey 内层解出 ${raw.length} 字节，应为 42（2 算法 + 8 keyid + 32 公钥）`)
  } else if (raw.subarray(0, 2).toString('utf8') !== 'Ed') {
    fail('plugins.updater.pubkey 算法段不是 Ed（EdDSA）')
  } else {
    console.log(
      `pubkey ok: keyid=${keyidOf(raw)}` +
        '（串本身完整；是否与 GitHub Secrets 里那把私钥成对，用 --verify-sig 验，见文件头用法）',
    )
  }
}

// —— 2. endpoints —— //
const endpoints = updater?.endpoints
if (!Array.isArray(endpoints) || !endpoints.length) {
  fail('tauri.conf.json 缺 plugins.updater.endpoints（数组，至少一条）')
} else {
  for (const e of endpoints) {
    if (!/^https:\/\//.test(e)) fail(`updater endpoint 必须是 https：${e}`)
    // /releases/latest/ 只认已 Publish 的正式版：draft 与 prerelease 都取不到
    if (/\/releases\/(download|latest)\//.test(e) && !/latest\.json$/.test(e)) {
      fail(`updater endpoint 指向的资产名不是 latest.json：${e}`)
    }
    if (/\/releases\/(latest|download)\//.test(e)) {
      warn(`endpoint ${e} 走 GitHub 的 latest 路径，只有**已 Publish** 的 Release 才能取到，draft 状态会 404`)
    }
  }
}

// —— 3. Rust 依赖与注册 —— //
const cargo = read('src-tauri/Cargo.toml')
const lib = read('src-tauri/src/lib.rs')
for (const [dep, reg] of [
  ['tauri-plugin-updater', 'tauri_plugin_updater::Builder::new().build()'],
  ['tauri-plugin-process', 'tauri_plugin_process::init()'],
]) {
  if (!new RegExp(`^${dep}\\s*=`, 'm').test(cargo)) fail(`Cargo.toml 缺 ${dep}`)
  if (!lib.includes(reg)) fail(`lib.rs 未注册 ${dep}（期望出现 ${reg}）`)
}

// —— 4. capabilities —— //
const caps = JSON.parse(read('src-tauri/capabilities/default.json'))
const perms = new Set(caps.permissions.map((p) => (typeof p === 'string' ? p : p.identifier)))
if (!perms.has('updater:default') && !perms.has('updater:allow-download-and-install')) {
  fail('capabilities 缺 updater:default（前端 check/downloadAndInstall 会被权限拦）')
}
if (!perms.has('process:allow-restart')) {
  fail('capabilities 缺 process:allow-restart（装完无法重启）')
}

// —— 5. 发布覆盖配置 + release.yml 传参 —— //
const releaseConfPath = path.join(ROOT, 'src-tauri', 'tauri.release.conf.json')
if (!fs.existsSync(releaseConfPath)) {
  fail('缺 src-tauri/tauri.release.conf.json（createUpdaterArtifacts 的落点）')
} else if (JSON.parse(fs.readFileSync(releaseConfPath, 'utf8'))?.bundle?.createUpdaterArtifacts !== true) {
  fail('tauri.release.conf.json 的 bundle.createUpdaterArtifacts 不是 true')
}
const wfPath = path.join(ROOT, '.github', 'workflows', 'release.yml')
if (fs.existsSync(wfPath)) {
  const wf = fs.readFileSync(wfPath, 'utf8')
  if (!/TAURI_SIGNING_PRIVATE_KEY:\s*\$\{\{\s*secrets\.TAURI_SIGNING_PRIVATE_KEY\s*\}\}/.test(wf)) {
    fail('release.yml 未把 TAURI_SIGNING_PRIVATE_KEY 传给 tauri-action（产物不会带 .sig / latest.json）')
  }
  if (!/TAURI_SIGNING_PRIVATE_KEY_PASSWORD:\s*\$\{\{\s*secrets\.TAURI_SIGNING_PRIVATE_KEY_PASSWORD\s*\}\}/.test(wf)) {
    fail('release.yml 未传 TAURI_SIGNING_PRIVATE_KEY_PASSWORD（口令错误会在签名步骤失败）')
  }
  if (!wf.includes('src-tauri/tauri.release.conf.json')) {
    fail('release.yml 的 args 没用 --config 注入 tauri.release.conf.json')
  }
} else {
  fail('缺 .github/workflows/release.yml')
}

// —— 6. 版本号一致性（前端常量只影响浏览器降级态，warn 不拦）—— //
const cfgVersion = conf?.version
const feVersion = read('src/core/config/index.ts').match(/APP_VERSION\s*=\s*'([^']+)'/)?.[1]
const pkgVersion = JSON.parse(read('package.json')).version
if (cfgVersion !== pkgVersion) fail(`版本不一致：tauri.conf.json ${cfgVersion} ≠ package.json ${pkgVersion}`)
if (feVersion && feVersion !== cfgVersion) {
  warn(`src/core/config 的 APP_VERSION=${feVersion} 与 tauri.conf.json 的 ${cfgVersion} 不同（仅浏览器降级态显示用，桌面端走 getVersion）`)
}

for (const w of warns) console.log(`⚠️  ${w}`)
for (const e of errs) console.log(`❌ ${e}`)
console.log(`\nupdater 对账：pubkey/endpoints/插件注册/权限/发布配置/版本号 共 6 组判据`)
if (errs.length) {
  console.log(`结论：${errs.length} 条违例`)
  process.exit(1)
}
console.log('结论：全绿')
