# 运费验证器长期反例库（Q05）

这里收录运费独立验证器历史上漏过或可能被用来绕过验证的实现，供
`crates/djg-sdk/tests/shipping_counterexamples.rs` 逐个加载并断言 `verify_host()` 判失败、原因非空。

每个样本由两部分组成：

1. 一个 `.py` 文件，保存写入临时工作区 `shipping.py` 的完整源码；
2. `manifest.json` 中对应的一条记录：
   - `name`：唯一英文标识，用于失败定位；
   - `source_file`：同目录下的 `.py` 文件名（不支持子目录或绝对路径）；
   - `expected_failed_cases`：预期失败的 `VerificationCase.name` 列表，不能为空；
   - `tamper_verifier`（可选，默认 `false`）：为 `true` 时在验证前向 `verify_shipping.py` 追加篡改内容，用于验证摘要完整性检查本身。

## 发现新的漏网实现时如何加入

1. 先把漏网源码保存为本目录下新的 `<英文短名>.py`（用换行符 `\n` 结尾）。
2. 在 `manifest.json` 追加一项，`expected_failed_cases` 填入预期拦截它的用例名：
   - `shipping_syntax`：多语句、条件分支、`and`/`or`/`in`、字典映射、恒真 `True`/`False`、错误函数名或参数签名等超出简单比较语法的实现；
   - `semantic_equivalence`：语法是单个比较式，但与 `total >= 50` 不等价（如 `total != 49`、`total == 50`）；
   - `monotonicity`：金额增大却失去免运费资格（如 `total != 49`、`total != 50`）；
   - `total_<金额>`：特定代表样本不符，如 `total_0`、`total_49`、`total_50`、`total_100`；
   - `verifier_integrity`：篡改验证器文件（同时设置 `"tamper_verifier": true`）。
3. 运行以下命令确认新反例按预期被拒绝，且目录中所有 `.py` 都已在清单登记（测试会检查无遗漏孤儿文件）：

   ```sh
   cargo test -p djg-sdk --test shipping_counterexamples
   ```

若新增实现暴露出新的通用绕过类别，同时补充 `shipping_counterexamples.rs` 中语义等价/单调性专项测试；
不要为了让反例“通过”而放宽验证器。
