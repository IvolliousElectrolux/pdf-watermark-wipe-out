# pdf-watermark-wipe-out

打开 PDF, 点选一处水印, 按内容和页面位置匹配每一页上相同的元素, 一次去掉. 指纹记在本机, 下次打开带同样水印的 PDF 会直接去掉.

预览依赖动态链接的 Pdfium (与 `pdfium-render` 的 `pdfium_6406` 对应, [bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries/releases/tag/chromium%2F6406) 的 `chromium/6406`). 编译本身不需要这个库. 运行时按下面顺序查找:

- 环境变量 `PDFIUM_DYNAMIC_LIB_PATH` (文件或所在目录)
- 可执行文件旁边, 或旁边的 `pdfium/`
- macOS app 包里的 `Contents/Frameworks`

| 系统 | 库文件 |
| --- | --- |
| Windows | `pdfium.dll` |
| macOS | `libpdfium.dylib` |

记忆文件:

- Windows: `%APPDATA%\pdf-watermark-wipe-out\memory.json`
- macOS: `~/Library/Application Support/pdf-watermark-wipe-out/memory.json`

```
cargo run --release
```

GitHub Actions 在 `windows-latest` 和 `macos-14` (arm64 本机, x86_64 交叉) 上编译, 并把对应的 Pdfium 打进 artifact.
