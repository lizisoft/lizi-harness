# Office 原生文档工具

Office 工具只在项目工作区内处理本地文件。模型和工作台共用原生 Rust 候选构建器，生成真实 OOXML 文件。安装 Microsoft Office、Python 或启用联网接口均非运行前提。

## 从工作台直接使用

打开项目后进入「设置 → 办公文档」，可直接查看、筛选、新建、修改副本或汇总文件。填入相对当前项目的文件路径。修改副本时先查看位置，再填写段落序号或单元格地址。新建表格可以直接粘贴用制表符分列的数据。新建演示文稿时，单独一行 `---` 表示换页。

直接操作不调用模型。工作台只写入新文件，预览在五分钟内可确认一次。要撤回新文件，可点击「查看记录与恢复」，再打开「历史恢复」。来源已被修改或输出路径已被占用时需要重新预览。「放入对话草稿」只填写待发送内容。对话模型调用写入工具时，即使开启了自动执行也会单独弹出确认。

## 工具与参数

| 工具 | 主要参数 | 结果 |
| --- | --- | --- |
| `office_read` | `path` | 结构化内容及文件 SHA-256。DOCX 段落和表格、XLSX 工作表及单元格值/公式/样式编号/图表引用、PPTX 幻灯片段落、PDF 按页文本 |
| `office_search` | `paths`、`query` | 指定文档内文字的字面匹配、文件路径和元素位置 |
| `office_create` | `path`、`content`、可选 `overwrite` | 生成 DOCX、XLSX 或 PPTX |
| `office_edit` | `source`、`path`、`edits`、可选 `overwrite` | 按结构位置生成修订副本，原件保持原字节 |
| `office_compose` | `sources`、`path`、可选 `title`、`overwrite` | 多份文档的提取内容汇总到 DOCX、XLSX 或 PPTX，保留来源位置 |

所有写入默认要求尚不存在的输出文件。写入已有文件需显式 `overwrite:true`，仍需通过审批、版本确认和恢复检查。副本编辑禁止输出路径与源文件相同。

## 创建示例

Word 采用宋体，正文五号（10.5 磅），标题和三级标题具有明确字号与层级，表格、图注继承相应字体。

```json
{"path":"报告.docx","content":{"blocks":[{"type":"title","text":"销售报告"},{"type":"heading1","text":"概况"},{"type":"paragraph","text":"正文"},{"type":"table","rows":[["地区","金额"],["华北",120]]},{"type":"caption","text":"表 1 月度销售"}]}}
```

Excel 支持多个工作表、不同类型的单元格、公式、预定义样式及真实柱状图或折线图。公式保存到工作簿，工具读取公式文字以及现有缓存值。公式计算由支持 XLSX 的电子表格程序完成；工具本身没有计算引擎。允许的预定义样式名包括 `normal`、`header`、`decimal`、`percent`、`date`、`title`。

```json
{"path":"销售.xlsx","content":{"sheets":[{"name":"数据","header":true,"rows":[["地区","金额"],["华北",120],["华东",{"formula":"SUM(B2,30)","style":"decimal"}]],"chart":{"type":"column","title":"区域金额","categories":"A2:A3","values":"B2:B3"}}]}}
```

PowerPoint 支持多页幻灯片、每页标题与正文段落，并生成 PPTX 中的主版和版式。

```json
{"path":"汇报.pptx","content":{"slides":[{"title":"销售报告","body":["本月收入","各区域表现"]}]}}
```

## 源文件修订及跨文档汇总

先用 `office_read` 获取位置。Word 和 PowerPoint 的文本目标需在指定段落唯一出现，可跨多个文本运行（run）；替换文本沿用首个运行的格式，其他运行及无关的 OOXML 部件保持原有内容。Excel 定点修改现有单元格值、公式或现有样式编号。原文件中的共享／数组公式单元格和有活动内容的文档会拒绝修改。

```json
{"source":"报告.docx","path":"报告-修订.docx","edits":[{"paragraph":3,"target":"原文","replacement":"修订内容"}]}
```

```json
{"source":"销售.xlsx","path":"销售-修订.xlsx","edits":[{"sheet":"数据","cell":"B2","value":135,"style_index":2}]}
```

```json
{"source":"汇报.pptx","path":"汇报-修订.pptx","edits":[{"slide":1,"paragraph":2,"target":"本月收入","replacement":"本月销售额"}]}
```

```json
{"sources":["报告.docx","销售.xlsx","汇报.pptx","资料.pdf"],"path":"汇总.docx","title":"资料汇总"}
```

跨文档汇总以结构化文字、单元格值、公式文本和来源位置生成新文档。可用于资料收集、提取和整理。公式不会被运行，表格、图形、母版或原版式不会被跨格式移植。

## 安全、审批与恢复

- 工具只在项目目录内接受指定文件路径，通过现有项目路径策略检查，拒绝私有目录、越界路径、符号链接、重解析点和多重硬链接。
- ZIP 输入上限为 32 MiB，单部件解压上限 16 MiB，总展开上限 96 MiB，最多 2048 个部件。拒绝逃逸部件名、重复部件、链接及 XML DTD。工具只在内存处理 ZIP，无解压到文件系统或网络行为。
- Office 写入审批建立完整结构化内容摘要及 SHA-256 绑定，包括源文件位置与版本。执行时重新生成候选并确认摘要、路径、源文件及目标版本，通过既有原子检查点写入机制发布输出。拒绝后的输出不变，已写入版本可依照现有恢复流程回退，手工改动受冲突校验保护。
- 创建公式使用函数白名单并禁止外部引用、DDE 与动态外部访问函数。原件副本编辑拒绝宏、活动部件、签名、外部关系等；无执行文档内脚本、打开应用或访问链接行为。
- PDF 仅进行保守的文本提取，8 MiB 输入上限及有界 Deflate 流解压。加密、压缩对象流、复合过滤器等复杂 PDF 可能不支持，扫描件需要额外 OCR 能力。

## 验收

在安装 `python-docx`、`openpyxl`、`python-pptx` 的开发环境中，运行以下命令。脚本建立临时项目、合成 Office 原件及 PDF，以回环模型驱动真实工具，并分别使用独立的 Office 文件库回读结果，检查审批哈希、源文件字节、查找位置、Word 字体、Excel 公式/样式/图表、PPT 内容、跨文件汇总、拒绝、危险公式、原地写入、过期来源和恢复行为。

```powershell
python -I -B -X utf8 scripts/verify-office.py --bin dist/lizi.exe
```
