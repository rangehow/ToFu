"""Shared user-intent vocabulary for built-in capability discovery (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

CAPABILITY_SEARCH_CONCEPTS: dict[str, tuple[str, ...]] = {
    'slides': (
        'slides', 'slide', 'deck', 'presentation', 'powerpoint', 'ppt',
        'pptx', 'keynote', 'slide deck', '幻灯片', '演示文稿', '演示',
        '课件', '路演',
    ),
    'video': (
        'video', 'videos', 'film', 'films', 'clip', 'clips', 'short video',
        'motion graphics', 'mg animation', '视频', '短视频', '影片', '短片',
        '宣传片', '科普视频', '视频成片',
    ),
    'image': (
        'image', 'images', 'picture', 'pictures', 'photo', 'illustration',
        'cover image', 'poster', 'artwork', '图片', '图像', '封面图', '配图',
        '海报', '插画',
    ),
    'page_render': (
        'render', 'rendered', 'render page', 'page preview', 'preview',
        'headless browser', 'chromium', 'visual check', 'frontend preview',
        'webpage preview', 'ui', '渲染', '预览', '实际打开', '真实浏览器',
        '看看效果', '网页效果', '页面效果', '前端页面', '界面效果',
    ),
    'browser_action': (
        'click', 'press', 'tap', 'type', 'fill', 'input', 'submit',
        'navigate', 'browse', 'dropdown', 'checkbox', 'scroll',
        'web page', 'webpage', 'website', 'button', 'form field',
        '浏览器', '网页操作', '点击页面', '网页填写',
    ),
}


def route_capability_aliases(group: str) -> tuple[str, ...]:
    """Return substring-safe aliases for one request-router group."""
    return tuple(_bridge.call('route_capability_aliases', {'group': str(group)}))


__all__ = ['CAPABILITY_SEARCH_CONCEPTS', 'route_capability_aliases']
