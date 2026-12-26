#!/usr/bin/env bash
# 界面进程里禁止同步调用会“泵消息”的 Win32 API。
#
# 原因：gpui 在分发输入事件时把 App 借出去了（`window.rs` 的 on_input →
# `handle.update(&mut cx, …)`）。这类 API 弹模态框时会在**当前线程**上跑一个
# 嵌套消息循环，队列里的前台任务被就地执行，那些任务里的 `this.update(cx, …)`
# 会第二次借用 App，直接 panic：
#
#   attempted mutable App borrow at gpui/src/app/async_context.rs
#   existing mutable borrow group began at gpui/src/window.rs…
#
# 而我们自己的 panic 钩子只能记一行日志，进程随之退出——表现就是“界面莫名其妙消失”，
# 且因为只有恰好到期时才重入，看起来是概率性的。
#
# 需要这类能力时，改成“登记意图 + 异步执行”：`cx.spawn` 里先让出一帧
# （`background_executor().timer(...).await`）再干活，或交给后台线程/引擎去做。
set -euo pipefail
cd "$(dirname "$0")/.."

ui=src/bin/szu-net-ui.rs
pattern='ShellExecute[A-Za-z]*|MessageBox[A-Za-z]*|DialogBox[A-Za-z]*|SHBrowseForFolder[A-Za-z]*|GetOpenFileName[A-Za-z]*|IFileDialog|TaskDialog'

# 注释里提到这些名字不算（文档本身就该写清楚禁止什么）。
if hits=$(grep -vE '^[[:space:]]*//' "$ui" | grep -nE "$pattern"); then
    echo "界面进程里出现了会泵消息的同步调用：" >&2
    echo "$hits" >&2
    exit 1
fi
echo "界面：没有发现会泵消息的同步调用。"
