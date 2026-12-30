# 关于这个 fork

基于 [SaladDay/cc-switch-cli](https://github.com/SaladDay/cc-switch-cli)，用于把 Mac 桌面版 CC Switch 的配置单向同步到 Linux 服务器。只加上游缺少的功能，其余保持和上游一致。

## 比上游多了什么

- 数据库版本 32，与桌面版一致。
- WebDAV 快照的加密上传和下载，使用桌面版的 v2 加密格式。
- 聚合模式（Stack）：代理模式下同时提供多家供应商的模型。命令是 `cc-switch proxy stack show|apply|enable|disable|set`。
- WebDAV 同步时附带 `mode-state.enc`，传递模式、路由和聚合成员。文件加密，不含本机状态和令牌。
- 供应商 `meta` 中不认识的字段在导入、保存和导出时保留。
- 工作流 `.github/workflows/ccsync.yml`，以及 `release.yml` 中排除本 fork 标签的一行。

## 分支

| 分支 | 内容 |
| --- | --- |
| `main` | 上游 `main` 的镜像，不放自己的提交 |
| `ccsync` | 上游的某个发布版本，加上我们的提交 |

远程 `upstream` 指向上游仓库，`origin` 指向 fork。

版本号写作 `5.13.1+ccsync.1`，对应标签 `v5.13.1-ccsync.1`。前半部分是上游版本，最后的数字是我们在该版本上的第几次发布。

## 跟进上游新版本

以下以上游 `v5.14.0` 为例。

```sh
git fetch upstream --tags
git switch main
git merge --ff-only upstream/main
git push origin main

git switch ccsync
git branch ccsync-before-5.14.0
git rebase --onto v5.14.0 "$(git merge-base ccsync upstream/main)"
```

处理冲突时先看上游是否已经实现同样的功能。已实现的，删掉我们的提交，改用上游的做法。`release.yml` 冲突时以上游内容为准，再补回 `- '!v*-ccsync.*'` 这一行。

如果上游提高了数据库版本，先确认 Mac 桌面版的数据库版本不高于它。服务器会拒绝比自己新的快照。

## 发布

1. 把 `src-tauri/Cargo.toml` 的版本改为 `5.14.0+ccsync.1`，在 `src-tauri` 下运行 `cargo check` 更新 `Cargo.lock`，然后提交。
2. 推送分支，等检查通过。变基后需要强制推送。

   ```sh
   git push --force-with-lease origin ccsync
   ```

3. 打标签并推送。标签与版本号不对应时工作流会失败。

   ```sh
   git tag v5.14.0-ccsync.1
   git push origin v5.14.0-ccsync.1
   ```

4. Release 中有 `cc-switch-linux-x64` 和 `SHA256SUMS`。下载后校验：

   ```sh
   sha256sum --check SHA256SUMS
   ```

只发布 Linux 版。Mac 只用它来加密上传，在本机构建，步骤见 ccsync 仓库的 README。

已发布的标签不要移动或重用，有问题就把最后的数字加一重新发布。Linux 版本在 Ubuntu 24.04 上构建，不保证能在更旧的系统上运行。

不要用 `cc-switch update` 更新，它会装回上游版本。服务器上用 ccsync 仓库的 `server/install.py` 更新，它会校验 SHA-256 并备份旧文件。

GitHub 默认关闭 fork 仓库的 Actions，首次使用需在仓库的 Actions 页面启用。

## 跳过的测试

上游 v5.13.1 未改动时有两个测试目标无法编译（本 fork 已修好），另有 15 个测试在 macOS 上失败。`ccsync.yml` 只在 Linux 上运行，跳过其中 13 个；另外两个只在 macOS 上失败：`concurrent_foreground_migrator_is_not_treated_as_daemon` 和 `init_rejects_unsafe_config_dir`。上游的 CI 没有运行其中大部分。其他测试失败都会阻止发布。每次跟进上游后，试着从 `BROKEN_TARGETS` 和 `BROKEN_TESTS` 中删掉已修好的项目。

## 什么时候不再需要这个 fork

上游的正式版本同时满足以下三条时，改回上游版本：

- 支持聚合模式，并能通过 WebDAV 同步聚合状态。
- 支持数据库版本 32 或桌面版当时使用的版本。
- 支持桌面版的 WebDAV v2 加密。

切换前先在一台服务器上确认，用上游版本下载同一份快照后，聚合成员和默认模型与 Mac 一致。`server/pull.py` 用到的 `proxy stack` 命令也要按上游的命令调整。
