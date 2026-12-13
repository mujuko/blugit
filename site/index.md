---
layout: home

hero:
  name: blugit
  text: Wi-Fiでつながらなくても、Bluetoothでチーム開発
  tagline: 近くのPC同士で、いつもの git clone / push / pull を。
  actions:
    - theme: brand
      text: 第1部 Git講座
      link: /git/
    - theme: brand
      text: 第2部 blugit講座
      link: /guide/
    - theme: alt
      text: インストール
      link: /guide/install

features:
  - title: ネットワークがなくても
    details: 端末同士が通信できないWi-Fiや、インターネットのない場所でも、Bluetoothで直接つながります。
  - title: いつものGitコマンドで
    details: 登録が済めば git clone blugit://登録名 のように、普段どおりのコマンドで使えます。
  - title: 登録は最初の1回だけ
    details: ゲストが接続コードで申し込み、ホストが y で承認します。次からはそのまま接続できます。
---

## 同じWi-Fiなのに、隣のPCとつながらない

端末同士が直接通信できないWi-Fiでも、blugit なら Bluetooth で2台のPCを直接つないで、Gitのリポジトリを共有できます。

<WifiScenario variant="after" />

## このガイドの読み方

| こんな人は | ここから |
|---|---|
| Gitを知らない（操作はAIに任せたい） | [第1部 Git講座（スライド）](./git/) |
| Gitは分かるので、blugit の使い方を知りたい | [第2部 blugit講座（スライド）](./guide/) |
| すぐに試したい | [講座：はじめての共有](./guide/#first-share) |
| ターミナルを使ったことがない | [ターミナルの基本](./guide/terminal) |
| エラーが出た | [困ったとき](./guide/troubleshooting) |
