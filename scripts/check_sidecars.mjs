// Sidecar 对账：tauri.conf.json 的 externalBin ↔ binaries/ 实体文件 ↔ capabilities 授权 ↔ CI 矩阵。
//
// 为什么必须机器化（WHY，不是叙述）：这三处由 Tauri 在**构建期**才串联校验，而开发机只有
// 一个 triple。2026-12-04 盘点时暴露两个本机测不出来的洞：
//   ① 6 个非 .exe 二进制在 git index 里是 100644 —— Linux/macOS 检出后装进安装包的
//      micromamba/bun 不可执行，运行时 spawn 直接 EACCES，Windows 上永远跑不出这个失败；
//   ② 矩阵加一档 triple、或删一个 sidecar，配置文件不报错，只有跑到那台 runner 上
//      `tauri build` 才失败，一轮 CI 要等几个任务全跑完才知道。
// 所以判据在本机就要覆盖全部平台，且换二进制后必须显式记账（--record）。
//
// 用法：
//   node scripts/check_sidecars.mjs                      # 本机 triple + 工作流矩阵全部 triple
//   node scripts/check_sidecars.mjs --require-target T --probe
//                                                        # CI 每档调用：只验 T，且 --probe 真跑一次 --version
//   node scripts/check_sidecars.mjs --config-only        # 只查三处配置（二进制未检出的快速 CI 档）
//   node scripts/check_sidecars.mjs --record             # 重写 scripts/sidecars.lock.json
import { execFileSync, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'

const ROOT = path.resolve(import.meta.dirname, '..')
const BIN_DIR = path.join(ROOT, 'src-tauri', 'binaries')
const LOCK = path.join(ROOT, 'scripts', 'sidecars.lock.json')
const WORKFLOW = path.join(ROOT, '.github', 'workflows', 'release.yml')

const argv = process.argv.slice(2)
const flag = (name) => argv.includes(`--${name}`)
const opt = (name) => {
  const i = argv.indexOf(`--${name}`)
  return i >= 0 ? argv[i + 1] : undefined
}
const CONFIG_ONLY = flag('config-only')
const PROBE = flag('probe')
const RECORD = flag('record')
const REQUIRE = opt('require-target')

const errs = []
const warns = []
const fail = (msg) => errs.push(msg)
const warn = (msg) => warns.push(msg)

// —— 1. 三处配置 —— //
const conf = JSON.parse(fs.readFileSync(path.join(ROOT, 'src-tauri', 'tauri.conf.json'), 'utf8'))
const externalBin = conf?.bundle?.externalBin ?? []
if (!externalBin.length) fail('tauri.conf.json 的 bundle.externalBin 为空')
for (const entry of externalBin) {
  if (/-[a-z0-9_]+-[a-z0-9_]+-[a-z0-9_]+(\.exe)?$/.test(entry)) {
    fail(`externalBin 写成了带 triple 后缀的桩名：${entry}（Tauri 会自动拼后缀，这里只能写桩名）`)
  }
}

const capDir = path.join(ROOT, 'src-tauri', 'capabilities')
const sidecarGrants = new Map() // externalBin 桩名 -> 授予它的 permission identifier 列表
if (fs.existsSync(capDir)) {
  for (const f of fs.readdirSync(capDir).filter((n) => n.endsWith('.json'))) {
    const cap = JSON.parse(fs.readFileSync(path.join(capDir, f), 'utf8'))
    for (const p of cap?.permissions ?? []) {
      if (typeof p !== 'object' || !String(p.identifier).startsWith('shell:allow-')) continue
      for (const a of p.allow ?? []) {
        if (a?.sidecar && a?.name) {
          const list = sidecarGrants.get(a.name) ?? []
          list.push(`${f}:${p.identifier}`)
          sidecarGrants.set(a.name, list)
        }
      }
    }
  }
}
for (const entry of externalBin) {
  if (!sidecarGrants.has(entry)) {
    fail(`capabilities 里没有 "${entry}" 的 shell:allow-* sidecar 授权（前端一旦用 Command.sidecar 就会被拒）`)
  }
}

const cargo = fs.readFileSync(path.join(ROOT, 'src-tauri', 'Cargo.toml'), 'utf8')
if (!/^tauri-plugin-shell\s*=/m.test(cargo)) fail('Cargo.toml 缺 tauri-plugin-shell 依赖')
const lib = fs.readFileSync(path.join(ROOT, 'src-tauri', 'src', 'lib.rs'), 'utf8')
if (!/tauri_plugin_shell::init/.test(lib)) fail('lib.rs 未注册 tauri_plugin_shell::init()')

// —— 2. 待验 triple 集合 —— //
const hostTriple = (() => {
  try {
    const out = execFileSync('rustc', ['-Vv'], { encoding: 'utf8' })
    return out.match(/^host:\s*(\S+)/m)?.[1]
  } catch {
    return undefined
  }
})()
const KNOWN_TRIPLES = new Set([
  'x86_64-pc-windows-msvc',
  'aarch64-pc-windows-msvc',
  'x86_64-apple-darwin',
  'aarch64-apple-darwin',
  'x86_64-unknown-linux-gnu',
  'aarch64-unknown-linux-gnu',
])
// runner 标签的默认架构：矩阵某行没写 target: 时按它补（macos-latest 是 arm64 runner，
// 交叉打 x64 必须显式给 target，所以真出现"没给 target 的 macos 行"就是要人看的情况）
const LABEL_TRIPLE = {
  'windows-latest': 'x86_64-pc-windows-msvc',
  'ubuntu-22.04': 'x86_64-unknown-linux-gnu',
  'ubuntu-24.04': 'x86_64-unknown-linux-gnu',
  'macos-latest': 'aarch64-apple-darwin',
}
const triples = new Set()
if (REQUIRE) {
  triples.add(REQUIRE)
  if (!KNOWN_TRIPLES.has(REQUIRE)) fail(`--require-target "${REQUIRE}" 不是已知 target triple`)
} else {
  if (hostTriple && !CONFIG_ONLY) triples.add(hostTriple)
  if (fs.existsSync(WORKFLOW)) {
    const wf = fs.readFileSync(WORKFLOW, 'utf8')
    const explicit = new Set()
    for (const m of wf.matchAll(/^\s*target:\s*([A-Za-z0-9_-]+-[A-Za-z0-9_-]+-[A-Za-z0-9_-]+)\s*$/gm)) {
      explicit.add(m[1])
      triples.add(m[1])
    }
    for (const m of wf.matchAll(/platform:\s*'([^']+)'/g)) {
      const mapped = LABEL_TRIPLE[m[1]]
      if (!mapped) {
        warn(`release.yml 的 runner 标签 "${m[1]}" 不在 LABEL_TRIPLE 表里，需人工补映射`)
        continue
      }
      triples.add(mapped)
    }
    if (!explicit.size) warn('release.yml 里没解析到 target: 行，矩阵架构全靠 runner 标签推断')
  } else if (!CONFIG_ONLY) {
    warn('缺 .github/workflows/release.yml，跨平台 sidecar 覆盖无法对账')
  }
}
for (const t of triples) {
  if (!KNOWN_TRIPLES.has(t)) fail(`待验 triple "${t}" 不在 KNOWN_TRIPLES 表里（后缀判断会失真，先补表）`)
}

// —— 3. 实体文件 + git index 权限位 —— //
const indexMode = new Map()
if (!CONFIG_ONLY) {
  try {
    for (const line of execFileSync('git', ['ls-files', '-s', '--', 'src-tauri/binaries'], {
      cwd: ROOT,
      encoding: 'utf8',
    }).split(/\r?\n/)) {
      const m = line.match(/^(\d{6})\s([0-9a-f]{40})\s\d+\t(.+)$/)
      if (m) indexMode.set(m[3].split('/').pop(), { mode: m[1], blob: m[2] })
    }
  } catch {
    warn('git 不可用，跳过 index 权限位与 blob 指纹校验')
  }
}

// --config-only 用于二进制未检出的快速 CI 档：跳过实体与权限位，只留配置一致性
const present = new Set()
if (!CONFIG_ONLY) {
  for (const triple of triples) {
    const ext = triple.endsWith('windows-msvc') ? '.exe' : ''
    for (const entry of externalBin) {
      const name = `${path.basename(entry)}-${triple}${ext}`
      const abs = path.join(BIN_DIR, name)
      if (!fs.existsSync(abs)) {
        fail(`缺 sidecar 实体：src-tauri/binaries/${name}（externalBin "${entry}" + triple ${triple}）`)
        continue
      }
      present.add(name)
      if (!indexMode.size) continue
      const rec = indexMode.get(name)
      if (!rec) {
        fail(`src-tauri/binaries/${name} 在磁盘上有但未入 git —— CI 检出不到，打包会缺文件`)
        continue
      }
      if (!ext && rec.mode !== '100755') {
        fail(`src-tauri/binaries/${name} 的 index 模式是 ${rec.mode}（不可执行）—— 非 Windows 档跑起来是 EACCES。修法：git update-index --chmod=+x src-tauri/binaries/${name}`)
      }
      if (ext && rec.mode !== '100644') warn(`${name} 的 index 模式是 ${rec.mode}（Windows 不看这个位，可忽略）`)
    }
  }
}

// 反向：binaries/ 里不属于任何 externalBin 桩名的文件 = 白占仓库体积
if (!CONFIG_ONLY && fs.existsSync(BIN_DIR)) {
  const stems = externalBin.map((e) => path.basename(e))
  for (const f of fs.readdirSync(BIN_DIR)) {
    if (!stems.some((s) => f.startsWith(`${s}-`))) {
      warn(`src-tauri/binaries/${f} 不属于任何 externalBin 桩名（${stems.join(' / ')}）—— 是死重，确认后删`)
      continue
    }
    if (!present.has(f) && ![...triples].some((t) => f.endsWith(`-${t}`) || f.endsWith(`-${t}.exe`))) {
      warn(`src-tauri/binaries/${f} 未被任何待验 triple 命中（可能是仓库里多出来的架构）`)
    }
  }
}

// —— 4. 台账（换二进制必须 --record，否则视为漂移）—— //
const measuredVersion = { bun: '1.4.1', micromamba: '2.8.1' }
const measuredBy = {
  bun: 'x86_64-pc-windows-msvc 档实测 --version；其余三档为内嵌版本串比对',
  micromamba: 'x86_64-pc-windows-msvc 档实测 --version；其余五档为内嵌版本串比对',
}
if (RECORD) {
  const lock = { _note: 'scripts/check_sidecars.mjs --record 生成。blob 变了必须重新记账，并在 PR 里说明换了哪个上游版本。', sidecars: {} }
  for (const entry of externalBin) {
    const stem = path.basename(entry)
    lock.sidecars[stem] = {
      version: measuredVersion[stem] ?? null,
      versionMeasuredBy: measuredBy[stem] ?? null,
      files: {},
    }
    if (!fs.existsSync(BIN_DIR)) continue
    for (const f of fs.readdirSync(BIN_DIR)) {
      if (!f.startsWith(`${stem}-`)) continue
      const rec = indexMode.get(f)
      lock.sidecars[stem].files[f] = {
        bytes: fs.statSync(path.join(BIN_DIR, f)).size,
        blob: rec?.blob ?? null,
        mode: rec?.mode ?? null,
      }
    }
  }
  fs.writeFileSync(LOCK, `${JSON.stringify(lock, null, 2)}\n`)
  console.log(`已写入 ${path.relative(ROOT, LOCK)}`)
} else if (fs.existsSync(LOCK) && !CONFIG_ONLY && indexMode.size) {
  const lock = JSON.parse(fs.readFileSync(LOCK, 'utf8'))
  for (const [stem, meta] of Object.entries(lock.sidecars ?? {})) {
    for (const [name, want] of Object.entries(meta.files ?? {})) {
      const got = indexMode.get(name)
      if (!got) continue
      if (want.blob && got.blob !== want.blob) {
        fail(`sidecar 内容漂移：${name} 的 blob ${got.blob.slice(0, 8)} ≠ 台账 ${String(want.blob).slice(0, 8)}。确认是有意升级后跑 node scripts/check_sidecars.mjs --record`)
      }
    }
    if (meta.version) {
      const missing = Object.keys(meta.files ?? {}).filter((n) => !indexMode.has(n))
      for (const n of missing) warn(`台账记了 ${n} 但 index 里没有`)
    }
  }
} else if (!fs.existsSync(LOCK) && !CONFIG_ONLY) {
  warn('缺 scripts/sidecars.lock.json，跑 node scripts/check_sidecars.mjs --record 建基线')
}

// —— 5. --probe：只有本机 triple 能真跑，CI 每档各自验 —— //
if (PROBE) {
  if (!hostTriple) fail('--probe 要跑二进制，但取不到 host triple（rustc 不在 PATH？）')
  let probed = 0
  for (const entry of externalBin) {
    const ext = hostTriple?.endsWith('windows-msvc') ? '.exe' : ''
    const abs = path.join(BIN_DIR, `${path.basename(entry)}-${hostTriple}${ext}`)
    if (!fs.existsSync(abs)) {
      fail(`--probe 无对象：本机档 src-tauri/binaries/${path.basename(abs)} 不存在`)
      continue
    }
    probed++
    const r = spawnSync(abs, ['--version'], { encoding: 'utf8', timeout: 30_000 })
    const out = `${r.stdout ?? ''}${r.stderr ?? ''}`.trim()
    const want = measuredVersion[path.basename(entry)]
    if (r.error) fail(`--probe 无法执行 ${path.basename(abs)}：${r.error.message}`)
    else if (r.status !== 0) fail(`--probe 失败：${path.basename(abs)} --version 退出码 ${r.status}`)
    else if (!out) fail(`--probe 零读数：${path.basename(abs)} --version 没输出任何内容`)
    else if (want && !out.includes(want)) fail(`--probe 版本不符：${path.basename(abs)} 报 "${out}"，台账是 ${want}`)
    else console.log(`probe ok: ${path.basename(abs)} -> ${out}`)
  }
  if (hostTriple && probed === 0 && externalBin.length) fail('--probe 一个二进制都没验到（externalBin 为空？）')
}

for (const w of warns) console.log(`⚠️  ${w}`)
for (const e of errs) console.log(`❌ ${e}`)
console.log(
  `\nsidecar 对账：externalBin ${externalBin.length} 个桩 / triple ${[...triples].length} 档 / 配置项 ${
    CONFIG_ONLY ? '（已跳过文件与权限位）' : '全部'
  }`,
)
if (errs.length) {
  console.log(`结论：${errs.length} 条违例`)
  process.exit(1)
}
console.log('结论：全绿')
