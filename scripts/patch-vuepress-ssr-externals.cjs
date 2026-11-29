// 修复 vuepress docs:build 期间每页报 "TypeError: Cannot redefine property: navbar"。
//
// 根因：@vuepress/bundler-webpack 的 SSR 打包配置只把 "vue" 设为 external，
// 导致 @vue/server-renderer 依赖的 @vue/runtime-core 等被内联进产物，形成两份
// Vue runtime：内联副本用自己模块的 EMPTY_OBJ 初始化实例 refs，而组件编译产物
// 里的 useTemplateRef 走 external 副本，比较的 EMPTY_OBJ 不是同一个对象，于是
// 把 navbar/navbar-brand 属性直接定义到全局哨兵对象上污染它，后续每页的新实例
// refs 都指向同一个被污染对象，重复 defineProperty（属性不可配置）即报错。
//
// 修复：把 @vue/* 一并设为 external，SSR 产物运行时从顶层 node_modules 取唯一
// 副本（与 require('vue') 链路解析到同一文件，require 缓存保证单实例）。
// 通过 postinstall 重放，保证重装依赖后补丁不丢。
const fs = require('fs');
const path = require('path');

const file = path.resolve(__dirname, '..', 'node_modules', '@vuepress', 'bundler-webpack', 'dist', 'index.js');
const target = 'config.externals(["vue"]);';
const replacement = 'config.externals(["vue", /^@vue\\//]);';

let code;
try {
  code = fs.readFileSync(file, 'utf8');
} catch {
  console.log('[patch-vuepress] @vuepress/bundler-webpack 未安装，跳过');
  process.exit(0);
}

if (code.includes(target)) {
  fs.writeFileSync(file, code.replace(target, replacement));
  console.log('[patch-vuepress] SSR externals 补丁已应用：@vue/* 外置为运行时依赖');
} else if (code.includes('@vue\\//')) {
  console.log('[patch-vuepress] 已打过补丁，跳过');
} else {
  console.log('[patch-vuepress] 未找到目标代码，bundler-webpack 版本可能已变化，请人工确认');
}
