## 1. daemon 清单端点

- [ ] 1.1 `GET /api/v1/changes/artifacts` handler（枚举活跃/归档 change 产物 + docs/superpowers 关联文档，路径规则集中单模块）+ 路由注册
- [ ] 1.2 handler 单测：活跃/归档/空项目三场景 + 类型标签断言

## 2. Web 面板

- [ ] 2.1 client 方法 `listChangeArtifacts()`；FilesPanel 加 "Changes" tab（活跃展开/归档折叠分组）
- [ ] 2.2 产物条目点击 → 既有 fs file 读取 → PreviewPanel Markdown 渲染；空态提示
- [ ] 2.3 vitest：分组渲染/点击预览 mock/空态

## 3. 收尾

- [ ] 3.1 全量 cargo lib + web test 绿；spec 4+3 Scenario 逐条核对
- [ ] 3.2 手动验证：daemon+web 起来点开本仓库真实 streaming change 产物
