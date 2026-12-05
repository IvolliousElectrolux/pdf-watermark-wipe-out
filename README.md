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

按记住的水印处理整个目录: 工具栏上「含子目录」决定是否连子目录一起处理 (再点一次变成「仅此层」), 然后点「按记忆批量」, 选来源目录和输出目录. 对得上的 PDF 写成「原名.去水印.pdf」, 子目录照原样放到输出目录, 不覆盖原稿. 已经带「.去水印」的文件会跳过. 没有对上记忆的文件列在右侧, 完整列表写在输出目录的「没有对应水印.txt」.

也可以按画出来的图片把一个目录里的 PDF 归成若干类, 一类一类点选. 字节不完全相同、但图案几乎一样的水印会并成一类. 已经扫过的 `图片分类.json` 会接着用, 只给还没有指纹的图补一次比对.

屏幕上吸到的 `#f4767b` 是 PDF 里的 `#ed1c24` (`0.929 0.11 0.141 rg`) 以大约 60% 透明度盖在白底上的结果. 两种都算这套水印. 「去除 #f4767b」去掉当前 PDF 里所有这种颜色的路径, 文字和图片, 不看位置, 并记进记忆. 「按颜色分类」再按形状把这些 PDF 分成多类, 文件多的一类排在前面. 记录在输出目录的 `颜色f4767b.json`, 不改 `图片分类.json`. 跳过进入下一类. 写出这一类时不用再点选. 双击 `pdf-watermark-wipe-out.exe` 打开窗口. 在命令行里用同目录的 `pdf-watermark-wipe-out.com` 按已记住的水印递归处理 (Windows 会优先找到 `.com`).

```
cargo run --release
```

GitHub Actions 在 `windows-latest` 和 `macos-15` (arm64 本机, x86_64 交叉) 上编译, 并把对应的 Pdfium 打进压缩包. 推送 `v*` 标签时, 三个压缩包挂到同名 Release. Windows 包里是 `pdf-watermark-wipe-out.exe`, `pdf-watermark-wipe-out.com` 和 `pdfium.dll`. macOS 包里是已签名的 `pdf-watermark-wipe-out.app` (Pdfium 在 `Contents/Frameworks`) 和命令行的 `pdf-watermark-wipe-outc`. 打开 `.app`, 不要直接双击里面的 Unix 可执行文件.
