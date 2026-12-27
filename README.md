# Momiji Editor

[English](README.en.md)

日本語の文章とコードを、軽く、安全に編集するためのテキストエディタです。macOS と Windows で同じように使えます。「可愛い・軽い・高機能」を目指して、Rust で書いたネイティブアプリです。Web ブラウザーの部品は使っていません。

![Markdown の分割表示](docs/images/markdown-split-ja.jpg)

## できること

- **テキスト編集**：複数のタブ、元に戻す・やり直す、検索と置換、行の移動・複製・結合、変更できるショートカット
- **矩形選択とマルチカーソル**：離れた場所をまとめて編集
- **Vi モード**：使いたい時だけオンにできます
- **Markdown**：編集、左右の分割表示、プレビュー、HTML と PDF への書き出し
- **アウトライン**：見出しの階層を組み替えながら書く長い文章に
- **比較**：2 つのファイルやフォルダーの違いを見て、片方へ反映
- **Grep**：フォルダーの中をまとめて検索
- **文字コード**：UTF-8、UTF-16、Shift_JIS（CP932）、EUC-JP など。改行は LF・CRLF・CR
- **保存と復旧**：未保存の編集を定期的に控え、異常終了の後に、中身を比べてから戻せます
- **AI（任意）**：要約、翻訳、校正など。**使わなくても、AI 以外の機能はすべて使えます**
- **LAN 共有（任意）**：信頼できる同じネットワークの Momiji Editor どうしで、テキストとファイルを渡せます

AI と LAN 共有は、オンにするまで通信しません。

![暗いテーマでのコード編集](docs/images/code-dark-ja.jpg)

## 対応する環境

| | 対象 | 動作を確かめた環境 |
|---|---|---|
| macOS | Apple シリコン（arm64） | Apple シリコンの Mac 2 台（うち 1 台は macOS 27.2） |
| Windows | 64 ビット（x86_64） | Windows 11 Pro、1 台 |

Intel の Mac 用はありません。ほかの版の OS や Windows 11 Home では、まだ確かめていません。[既知の制限](docs/known-limitations.md)もご覧ください。

## 入手と起動

配布ページから ZIP を入手し、展開してください。インストーラーはありません。

- **macOS**：`Momiji Editor.app` を「アプリケーション」へ移して開きます。
- **Windows**：`momiji.exe` を好きなフォルダーに置いて開きます。管理者の権限は要りません。

この版には、Apple の公証も Windows のコード署名もありません。そのため、初めて開く時に OS の警告が出ます。開く前に、入手した ZIP の SHA-256 が配布ページの値と同じことを確かめてください。手順は[使い方](docs/guide.md#初めて開く時)にあります。

## 文書

- [使い方](docs/guide.md)
- [既知の制限](docs/known-limitations.md)
- [ソースからのビルド](docs/build.md)
- [変更の記録](CHANGELOG.md)
- [不具合の報告と参加のしかた](CONTRIBUTING.md)
- [安全性の問題の報告](SECURITY.md)

## ライセンス

[Apache License 2.0](LICENSE)。使っているライブラリのライセンスは、配布物の `THIRD-PARTY-LICENSES.txt` にあります。
