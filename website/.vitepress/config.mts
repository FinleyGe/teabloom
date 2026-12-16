import { defineConfig } from 'vitepress'

const base = process.env.VITEPRESS_BASE || '/teabloom/'

export default defineConfig({
  base,
  title: 'Teabloom',
  description:
    'Native GPUI + PostgreSQL TreeGrid & structured data workspace with QuickJS formulas and first-class AI MCP.',
  cleanUrls: true,
  ignoreDeadLinks: false,
  lastUpdated: true,

  head: [
    ['link', { rel: 'icon', type: 'image/png', href: `${base}icon.png` }],
    ['meta', { name: 'theme-color', content: '#266850' }],
  ],

  themeConfig: {
    logo: '/icon.png',
    search: {
      provider: 'local',
      options: {
        locales: {
          zh: {
            translations: {
              button: {
                buttonText: '搜索文档',
                buttonAriaLabel: '搜索文档',
              },
              modal: {
                noResultsText: '无法找到相关结果',
                resetButtonTitle: '清除查询条件',
                footer: {
                  selectText: '选择',
                  navigateText: '切换',
                  closeText: '关闭',
                },
              },
            },
          },
        },
      },
    },
    socialLinks: [
      { icon: 'github', link: 'https://github.com/FinleyGe/teabloom' },
    ],
  },

  locales: {
    root: {
      label: 'English',
      lang: 'en-US',
      themeConfig: {
        nav: [
          { text: 'Guide', link: '/guide/getting-started' },
          { text: 'AI & MCP', link: '/ai/mcp' },
          {
            text: 'Releases',
            link: 'https://github.com/FinleyGe/teabloom/releases',
          },
        ],
        sidebar: [
          {
            text: 'Guide',
            items: [
              { text: 'Getting Started', link: '/guide/getting-started' },
              {
                text: 'TreeGrid & Multi-View',
                link: '/guide/treegrid-and-views',
              },
              { text: 'QuickJS Formulas', link: '/guide/formulas' },
              {
                text: 'Data, Audit & Widgets',
                link: '/guide/data-audit-widgets',
              },
            ],
          },
          {
            text: 'AI & MCP',
            items: [
              { text: 'MCP Server & 22 Tools', link: '/ai/mcp' },
              { text: 'Official Agent Skills', link: '/ai/skills' },
            ],
          },
        ],
        outline: {
          label: 'On this page',
          level: [2, 3],
        },
        docFooter: {
          prev: 'Previous page',
          next: 'Next page',
        },
        footer: {
          message: 'Released under the Apache-2.0 License.',
          copyright: 'Copyright © Teabloom Contributors',
        },
      },
    },

    zh: {
      label: '简体中文',
      lang: 'zh-CN',
      link: '/zh/',
      title: 'Teabloom',
      description:
        '基于 Rust、GPUI 与 PostgreSQL 的原生高性能树形多维表工作区，内置 QuickJS 公式引擎与原生 AI MCP 协作。',
      themeConfig: {
        nav: [
          { text: '使用指南', link: '/zh/guide/getting-started' },
          { text: 'AI 与 MCP', link: '/zh/ai/mcp' },
          {
            text: '下载发布',
            link: 'https://github.com/FinleyGe/teabloom/releases',
          },
        ],
        sidebar: [
          {
            text: '使用指南',
            items: [
              { text: '快速开始', link: '/zh/guide/getting-started' },
              {
                text: 'TreeGrid 与多视图',
                link: '/zh/guide/treegrid-and-views',
              },
              { text: 'QuickJS 公式引擎', link: '/zh/guide/formulas' },
              {
                text: '批量数据、审计与小组件',
                link: '/zh/guide/data-audit-widgets',
              },
            ],
          },
          {
            text: 'AI 与 MCP',
            items: [
              { text: 'MCP 服务端与 22 个工具', link: '/zh/ai/mcp' },
              { text: '官方 Agent Skills', link: '/zh/ai/skills' },
            ],
          },
        ],
        outline: {
          label: '本页目录',
          level: [2, 3],
        },
        docFooter: {
          prev: '上一页',
          next: '下一页',
        },
        lastUpdated: {
          text: '最后更新于',
        },
        darkModeSwitchLabel: '外观主题',
        lightModeSwitchTitle: '切换到浅色模式',
        darkModeSwitchTitle: '切换到深色模式',
        sidebarMenuLabel: '菜单',
        returnToTopLabel: '返回顶部',
        langMenuLabel: '切换语言',
        footer: {
          message: '基于 Apache-2.0 协议开源发布。',
          copyright: 'Copyright © Teabloom Contributors',
        },
      },
    },
  },
})
