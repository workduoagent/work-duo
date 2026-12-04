// 工作区卫生检查：抓"命令行里的 > 被当成输出重定向"造出来的垃圾文件。
//
// 为什么要有这条（WHY，不是叙述）：2026-12-04 值守期间，我在 Git Bash 里用内联命令改 markdown，
// 命令文本里的引用符号 `>` 被 shell 解析成输出重定向，于是仓库根目录凭空多出几个
// 以中文句子命名的 0 字节文件（如「**用途**：QBot」「**存放位置**：。」）。
// 它们不报错、不进 diff、只污染用户的文件列表，而且**人眼才会发现**——所以判据必须机器化。
//
// 判据：仓库根目录 + 向下 3 层内，出现下列任一项即非 0 退出：
//   ① 文件名含中文标点（：。，、）或零宽字符（​-‏﻿）；
//   ② 根目录出现无扩展名且不在白名单的条目。
// 用法：node scripts/check_root_hygiene.mjs   或   npm run check:hygiene
import fs from 'node:fs'
import path from 'node:path'

const ROOT = path.resolve(import.meta.dirname, '..')
const SKIP_DIRS = new Set(['node_modules', '.git', 'target', 'target-sb', 'dist', 'dist-ssr', '.next', 'public'])
// 根目录允许的无扩展名条目（目录与已知文件）
const ALLOW_ROOT = new Set([
  '.github', '.gitignore', '.gitattributes', '.vscode', '.idea', '.workspace', '.norms',
  'src', 'src-tauri', 'scripts', 'docs', 'tests', 'e2e', 'migrations', 'assets',
  'README.md', 'LICENSE', 'package.json', 'package-lock.json', 'pnpm-lock.yaml', 'pnpm-workspace.yaml',
  'tsconfig.json', 'tsconfig.node.json', 'vite.config.ts', 'vitest.config.ts', 'index.html',
  'tailwind.config.js', 'postcss.config.js', 'eslint.config.js', 'eslint.config.mjs', '.eslintrc.cjs',
  'components.json', 'dev-server.log', 'start.bat', 'start.sh', 'Procfile', 'Dockerfile',
])
const BAD_NAME = /[​-‏﻿、␣]|：|。|，|、/

const bad = []
const stack = [[ROOT, 0]]
while (stack.length) {
  const [dir, depth] = stack.pop()
  let entries = []
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true })
  } catch {
    continue
  }
  for (const e of entries) {
    const full = path.join(dir, e.name)
    if (e.isDirectory()) {
      if (!SKIP_DIRS.has(e.name) && depth < 2) stack.push([full, depth + 1])
      continue
    }
    if (BAD_NAME.test(e.name)) {
      let size = -1
      try {
        size = fs.statSync(full).size
      } catch {}
      bad.push({ file: path.relative(ROOT, full), why: '文件名含中文标点或零宽字符', size })
      continue
    }
    if (depth === 0 && !e.name.includes('.') && !ALLOW_ROOT.has(e.name)) {
      bad.push({ file: e.name, why: '根目录无扩展名且不在白名单', size: fs.statSync(full).size })
    }
  }
}

if (bad.length) {
  console.log(`FAIL 工作区不干净：${bad.length} 个可疑文件`)
  for (const b of bad) console.log(`  ${JSON.stringify(b.file)} — ${b.why}，${b.size} bytes`)
  console.log('处理：确认是重定向残留后删除；确属需要的条目，请把它加进本脚本 ALLOW_ROOT 并说明理由。')
  process.exit(1)
}
console.log('OK 工作区卫生检查通过（无垃圾文件名，根目录无未登记的无扩展名条目）')
