import {useCallback, useEffect, useLayoutEffect, useRef, useState, type ComponentType} from 'react'
import {useLocation, useNavigate} from 'react-router-dom'
import {
    LayoutDashboard,
    Boxes,
    BookOpen,
    Bot,
    Users,
    Settings,
    Sparkles,
    Plug,
    Wand2,
    Puzzle,
    Server,
    ChevronDown,
} from 'lucide-react'
import {WindowControls} from './WindowControls'
import {ThemeToggle} from './ThemeToggle'
import {isTauri} from '@/core/config'
import {ROUTES} from '@/core/router/paths'
import {useAppSelector} from '@/core/store'
import {selectUpdateDot} from '@/core/store/slices/updateSlice'
import {UpdateDialog} from '@/components/update/UpdateDialog'

interface MenuNode {
    key: string
    label: string
    icon: ComponentType<{className?: string}>
    /** 已建成页面的路由；缺省则点击仅高亮不跳转。 */
    path?: string
    /** 存在子项即为「分组」，点击展开下拉而非跳转。 */
    children?: MenuNode[]
}

// 顶栏菜单树：百宝箱为分组（含 LLM / MCP / Skill 下拉）；其余为一级叶子。
//
// 🔴 首页菜单暂时移除（2026-10-08，用户决定）：首页内容尚未设计好，不想在正式
// 菜单里暴露半成品入口。移除前 F042 曾补「首页」项以解决「用户只能手输 hash 才能
// 回首页」——那个诉求现在由**默认落地页**承担：应用启动时 hash 为空即渲染 index
// route（`/`），效果等价于「打开就是首页」，且不占菜单位。
// 待首页设计定稿后，把下面一行加回 MENUS 即可（同时在 lucide import 里补回 `Home,`）：
//   {key: 'home', label: '首页', icon: Home, path: ROUTES.dashboard},
// 届时 routeToTopKey 的 `pathname === ROUTES.dashboard` 分支也需一并恢复。
const MENUS: MenuNode[] = [
    {
        // 2026-10-13 加回「工作台」菜单（控制塔方案落地，接替 2026-10-08 移除的「首页」）。
        // path 是 '/'，routeToTopKey 对它做精确匹配（startsWith 会吞掉所有路由）。
        key: 'workbench',
        label: '工作台',
        icon: LayoutDashboard,
        path: ROUTES.dashboard,
    },
    {
        key: 'treasure',
        label: '百宝箱',
        icon: Boxes,
        children: [
            {key: 'llm', label: 'LLM', icon: Sparkles, path: ROUTES.modelSettings},
            {key: 'mcp', label: 'MCP', icon: Plug, path: ROUTES.mcpHub},
            {key: 'skill', label: 'Skill', icon: Wand2, path: ROUTES.skillHub},
            {key: 'plugin', label: '插件', icon: Puzzle, path: ROUTES.pluginHub},
            {key: 'server', label: '服务器', icon: Server, path: ROUTES.serverHub},
        ],
    },
    {key: 'kb', label: '知识库', icon: BookOpen, path: ROUTES.knowledge},
    {key: 'agent', label: '智能体', icon: Bot, path: ROUTES.agentStudio},
    {key: 'squads', label: '小分队', icon: Users, path: ROUTES.squadsWorkspace},
    {key: 'settings', label: '设置', icon: Settings, path: ROUTES.settings},
]

// 子项 → 父项 key，用于子项页高亮时滑块回退到父容器。
const PARENT_OF: Record<string, string> = {}
MENUS.forEach((m) => (m.children ?? []).forEach((c) => (PARENT_OF[c.key] = m.key)))

/**
 * 路由 → 顶栏选中项。
 *
 * F047：原先是逐条 `if (pathname.startsWith(...))` 且**只覆盖 4 条路由**，
 * 导致 `/knowledge` / `/skill-hub` / `/mcp-hub` / `/plugin-hub` / `/server-hub` /
 * `/settings` 等 8 条已注册路由进页面后**选中胶囊消失**（`useEffect` 里
 * `if (!top) return` 直接跳过），用户看不出自己在哪一页。
 *
 * 现改为**数据驱动**：从 MENUS 反查（叶子按 path、子项按父容器回退），
 * 新增菜单项只需改MENUS 一处，不必再维护这份映射。
 *
 * 🔴 2026-10-08（首页菜单移除）：`/` 不再有对应菜单项，故返回 `null` 而非 `'home'`——
 * 否则 selected 指向一个不存在的 key，`measure()` 里
 * `querySelector('[data-nav-value="home"]')` 返回 null → 滑块静默不定位，
 * 且 `if (!top) return` 会让后续路由变化也不更新选中态。
 * 首页当前是**默认落地页**（hash 为空即渲染它），本就没有菜单入口，不参与高亮。
 */
export function routeToTopKey(pathname: string): string | null {
    // 叶子菜单：path 前缀匹配（如 /knowledge/:id 仍归属「知识库」）。
    // 工作台 path 是 '/'，必须精确匹配——否则 startsWith('/') 会先于其他菜单命中每一条路由，
    // 全站高亮都被它吞掉（上面的独立精确分支挡不住，循环仍会重复命中同一个 key）。
    for (const m of MENUS) {
        if (m.children || !m.path) continue
        if (m.path === '/' ? pathname === '/' : pathname.startsWith(m.path)) return m.key
    }
    // 分组：任一子项的 path 命中即高亮该分组（原先这里只硬编码了百宝箱）
    for (const m of MENUS) {
        if (!m.children) continue
        for (const c of m.children) {
            if (c.path && pathname.startsWith(c.path)) return m.key
        }
    }
    // 沙箱页归属「设置」（无独立菜单项，与原行为一致）
    if (pathname.startsWith(ROUTES.sandboxPython) || pathname.startsWith(ROUTES.sandbox)) return 'settings'
    return null
}

/**
 * 自定义窗口头（decorations:false）。
 *  - 左侧：图片 Logo + 固定品牌名 + 版本号胶囊徽章
 *  - 中部：稳定一级标签栏（选中滑块令牌化、明暗可读；百宝箱用下拉而非原地钻取变形）
 *  - 右侧：主题切换 + 分隔线 + 窗口控制三键
 * 菜单使用纯 HTML 实现（不依赖任何 UI 库组件），避免内部样式与自定义胶囊层叠冲突。
 */
export function TopBar() {
    const navigate = useNavigate()
    const location = useLocation()
    const [version, setVersion] = useState('0.0.1')
    const [selected, setSelected] = useState<string>(
        () => routeToTopKey(location.pathname) ?? '',
    )
    /** 当前展开的下拉分组 key（仅百宝箱）；null 表示无下拉。 */
    const [openKey, setOpenKey] = useState<string | null>(null)
    const [ready, setReady] = useState(false)
    /** 有新版本待装：红点挂在版本胶囊上，点击开更新弹窗（判据见 updateSlice） */
    const updateDot = useAppSelector(selectUpdateDot)
    const availableVersion = useAppSelector((s) => s.update.available?.version)
    const [updateOpen, setUpdateOpen] = useState(false)

    const listRef = useRef<HTMLDivElement>(null)
    const thumbRef = useRef<HTMLSpanElement>(null)
    const groupRef = useRef<HTMLDivElement>(null)

    // 直写滑块的 CSS 变量（--pill-x / --pill-w）。仅在选中变化 / 字体加载 / 容器尺寸变化时
    // 测量一次（单次 rAF），不再钻取期逐帧跟踪——选中项稳定，CSS transition 负责平滑过渡。
    const measure = useCallback(() => {
        const list = listRef.current
        const thumbEl = thumbRef.current
        if (!list || !thumbEl) return
        let el = list.querySelector<HTMLElement>(`[data-nav-value="${selected}"]`)
        // 子项页：选中项位于下拉内，回退到父容器项定位滑块。
        if (!el) {
            const p = PARENT_OF[selected]
            if (p) el = list.querySelector<HTMLElement>(`[data-nav-value="${p}"]`)
        }
        if (!el) return
        const listBox = list.getBoundingClientRect()
        const itemBox = el.getBoundingClientRect()
        // 滑块相对 item 包围盒内缩 INSET，使选中底片四周留呼吸感；
        // 否则首个/末个菜单项选中时蓝底会直接贴到胶囊内边框（视觉拥挤）。
        const INSET = 3
        const x = itemBox.left - listBox.left - list.clientLeft + list.scrollLeft + INSET
        thumbEl.style.setProperty('--pill-x', `${x}px`)
        thumbEl.style.setProperty('--pill-w', `${Math.max(0, itemBox.width - INSET * 2)}px`)
    }, [selected])

    // 路由变化时同步高亮（例如从其他入口进入 model-settings）。
    useEffect(() => {
        const top = routeToTopKey(location.pathname)
        if (!top) return
        const child = MENUS.find((m) => m.key === top)
            ?.children?.find((c) => c.path && location.pathname.startsWith(c.path))
        setSelected(child?.key ?? top)
    }, [location.pathname])

    // 选中变化后补一次测量（字体/布局稳定）。
    useLayoutEffect(() => {
        measure()
        const raf = requestAnimationFrame(() => measure())
        return () => cancelAnimationFrame(raf)
    }, [measure])

    // 容器尺寸变化 / 字体就绪时重测滑块位置。
    useEffect(() => {
        const list = listRef.current
        if (!list) return
        const ro = new ResizeObserver(() => measure())
        ro.observe(list)
        return () => ro.disconnect()
    }, [measure])

    useEffect(() => {
        let alive = true
        document.fonts?.ready
            .then(() => {
                if (alive) measure()
            })
            .catch(() => {
            })
        return () => {
            alive = false
        }
    }, [measure])

    useEffect(() => {
        const raf = requestAnimationFrame(() => setReady(true))
        return () => cancelAnimationFrame(raf)
    }, [])

    // 点击分组外部关闭下拉。
    useEffect(() => {
        if (!openKey) return
        const onDown = (e: MouseEvent) => {
            if (groupRef.current && !groupRef.current.contains(e.target as Node)) {
                setOpenKey(null)
            }
        }
        document.addEventListener('mousedown', onDown)
        return () => document.removeEventListener('mousedown', onDown)
    }, [openKey])

    useEffect(() => {
        if (!isTauri) return
        let alive = true
        import('@tauri-apps/api/app')
            .then(({getVersion}) => getVersion())
            .then((v) => {
                if (alive) setVersion(v)
            })
            .catch(() => {
            })
        return () => {
            alive = false
        }
    }, [])

    const handleSelect = (node: MenuNode) => {
        // 分组：切换下拉展开，不跳转。
        if (node.children?.length) {
            setOpenKey((prev) => (prev === node.key ? null : node.key))
            setSelected(node.key)
            return
        }
        // 叶子：跳转并关闭下拉。
        if (node.path) navigate(node.path)
        setSelected(node.key)
        setOpenKey(null)
    }

    const handleChild = (child: MenuNode) => {
        if (child.path) navigate(child.path)
        setSelected(child.key)
        setOpenKey(null)
    }

    return (
        <header className="app-topbar" data-tauri-drag-region>
            {/* 左侧：品牌区 */}
            <div className="app-topbar__brand no-drag-region">
                <img src="/app.png" alt="Work Duo" className="app-brand-logo"/>
                <span className="app-topbar__brand-name">Work Duo</span>
                <div
                    className={`app-version-tag${updateDot ? ' is-updatable' : ''}`}
                    title={updateDot ? `发现新版本 v${availableVersion}，点击查看` : '当前版本'}
                    onClick={updateDot ? () => setUpdateOpen(true) : undefined}
                >
                    <span className="app-version-tag__text">v{version}</span>
                    {updateDot && <span className="app-version-tag__dot" aria-hidden="true" />}
                </div>
                <UpdateDialog open={updateOpen} onOpenChange={setUpdateOpen} />
            </div>

            {/* 中部：稳定一级标签栏（纯 HTML，无第三方组件依赖） */}
            <div className="app-topbar__nav no-drag-region">
                <nav
                    className="app-nav-pills"
                    data-ready={ready}
                    data-open={openKey !== null}
                >
                    <div className="app-nav-pills__list" ref={listRef}>
                        {/* 滑块（几何由 measure() 直写 CSS 变量驱动） */}
                        <span className="app-nav-pills__thumb" ref={thumbRef} aria-hidden="true"/>

                        {MENUS.map((node) =>
                            node.children?.length ? (
                                <div
                                    key={node.key}
                                    className="app-nav-pills__group"
                                    ref={node.key === 'treasure' ? groupRef : undefined}
                                >
                                    <button
                                        type="button"
                                        data-nav-value={node.key}
                                        className={`app-nav-pills__item${
                                            selected === node.key || PARENT_OF[selected] === node.key
                                                ? ' app-nav-pills__item--active'
                                                : ''
                                        }${openKey === node.key ? ' app-nav-pills__item--open' : ''}`}
                                        onClick={() => handleSelect(node)}
                                        aria-haspopup="true"
                                        aria-expanded={openKey === node.key}
                                    >
                                        <node.icon className="app-nav-pills__icon"/>
                                        <span className="app-nav-pills__label">{node.label}</span>
                                        <ChevronDown className="app-nav-pills__caret"/>
                                    </button>

                                    {openKey === node.key && (
                                        <div className="app-nav-pills__pop" role="menu">
                                            {node.children.map((c) => (
                                                <button
                                                    key={c.key}
                                                    type="button"
                                                    role="menuitem"
                                                    className={`app-nav-pills__pop-item${
                                                        selected === c.key ? ' app-nav-pills__pop-item--active' : ''
                                                    }`}
                                                    onClick={() => handleChild(c)}
                                                >
                                                    <c.icon className="app-nav-pills__icon"/>
                                                    <span className="app-nav-pills__label">{c.label}</span>
                                                </button>
                                            ))}
                                        </div>
                                    )}
                                </div>
                            ) : (
                                <button
                                    key={node.key}
                                    type="button"
                                    data-nav-value={node.key}
                                    className={`app-nav-pills__item${
                                        selected === node.key ? ' app-nav-pills__item--active' : ''
                                    }`}
                                    onClick={() => handleSelect(node)}
                                >
                                    <node.icon className="app-nav-pills__icon"/>
                                    <span className="app-nav-pills__label">{node.label}</span>
                                </button>
                            ),
                        )}
                    </div>
                </nav>
            </div>

            {/* 右侧 */}
            <div className="app-topbar__actions no-drag-region">
                <ThemeToggle/>
                <span className="app-topbar__divider"/>
                <WindowControls/>
            </div>
        </header>
    )
}
