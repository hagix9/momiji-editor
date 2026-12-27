# 不具合の報告と参加のしかた / Reporting problems and contributing

## 不具合の報告

Issue に、版、OS とその版、したこと、起きたこと、期待したことを書いてください。個人の文書、パス、利用者名、通知、ほかのアプリが写った画面写真は載せないでください。問題を見せるファイルは、作り物の内容で用意してください。安全性の問題は [SECURITY.md](SECURITY.md) へ。

## 変更の提案

大きな変更は、先に Issue で相談してください。提案は Apache License 2.0 で受け取ります。ほかの製品のコードや画像を写したものは受け取れません。新しい依存ライブラリは、理由とライセンスを書いてください。

コードのコメントにある「Phase」などの番号は開発中の記録の番号で、その記録はこのリポジトリにはありません。

送る前に：

```bash
cargo fmt --all --check
cargo test --locked --workspace
```

全体で 20 分以上かかることがあります。10 分ほど進まないように見える試験が 1 つあります。
The whole run can take more than 20 minutes; one test alone can take about 10.

---

## Reporting problems

In an issue, give the version, the system and its version, what you did, what happened and what you expected. Do not post personal documents, paths, user names, or screenshots that show notifications or other programs. Prepare sample files with made-up content. For security problems, see [SECURITY.md](SECURITY.md).

## Proposing changes

Discuss large changes in an issue first. Contributions are accepted under the Apache License 2.0. Code or images copied from other products cannot be accepted. Give the reason and the licence for a new dependency. Numbers such as "Phase" in code comments refer to development records that are not in this repository. Run the two commands above before you send a change.
