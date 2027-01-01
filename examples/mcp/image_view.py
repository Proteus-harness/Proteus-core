#!/usr/bin/env python3
"""Workspace-only image previews for Proteus (stdio MCP, Linux, Pillow)."""

import base64
import io
import json
import os
import stat
import sys

from PIL import Image, ImageOps

MAX_FILE = 24 * 1024 * 1024
MAX_PIXELS = 32_000_000
MAX_PREVIEW = 1024 * 1024
FORMATS = ('PNG', 'JPEG', 'WEBP', 'GIF')
TOOL = {
    'name': 'view',
    'description': (
        'See a local screenshot or picture as an image, not terminal text. '
        'PNG/JPEG/WebP/GIF (first frame). Use a crop for small text or pixel details. '
        'Only open task-related images safe to send to the model.'
    ),
    'inputSchema': {
        'type': 'object', 'additionalProperties': False, 'required': ['path'],
        'properties': {
            'path': {'type': 'string', 'minLength': 1, 'maxLength': 4096,
                     'description': 'Relative path within this workspace, no symlinks.'},
            'crop': {'type': 'array', 'items': {'type': 'integer', 'minimum': 0},
                     'minItems': 4, 'maxItems': 4,
                     'description': '[left, top, width, height] in original upright pixels.'},
            'max_edge': {'type': 'integer', 'minimum': 128, 'maximum': 2048,
                         'description': 'Longest preview side in pixels (default 1600). No upscaling.'},
        },
    },
}


class PreviewError(ValueError):
    """An actionable message that is safe to include in the transcript."""


def read_local(path):
    # Anchor each component, including the last, to an already-open directory.
    # A concurrent rename cannot substitute a symlink between check and read.
    if not isinstance(path, str) or not 1 <= len(path) <= 4096 or '\0' in path or path.startswith('/'):
        raise PreviewError('Use a workspace-relative file path.')
    parts = path.split('/')
    if '..' in parts or not parts[-1]:
        raise PreviewError('Expected a file within the workspace.')
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    fd = os.open('.', flags | os.O_DIRECTORY)
    try:
        for part in parts[:-1]:
            if part not in ('', '.'):
                child = os.open(part, flags | os.O_DIRECTORY, dir_fd=fd)
                os.close(fd)
                fd = child
        with open(parts[-1], 'rb', opener=lambda name, _: os.open(name, flags, dir_fd=fd)) as file:
            info = os.fstat(file.fileno())
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= MAX_FILE:
                raise PreviewError('Expected a nonempty regular image file up to 24 MiB.')
            return file.read(info.st_size)
    finally:
        os.close(fd)


def preview(args):
    if not isinstance(args, dict) or args.keys() - TOOL['inputSchema']['properties'].keys():
        raise PreviewError('Unexpected preview arguments.')
    edge = args.get('max_edge', 1600)
    if type(edge) is not int or not 128 <= edge <= 2048:
        raise PreviewError('max_edge must be an integer from 128 to 2048.')
    data = read_local(args.get('path'))
    with Image.open(io.BytesIO(data), formats=FORMATS) as source:
        if source.width * source.height > MAX_PIXELS:
            raise PreviewError('Image exceeds 32 megapixels.')
        image = ImageOps.exif_transpose(source)
    width, height = image.size
    label = f'{width}x{height} px'
    if 'crop' in args:
        box = args['crop']
        if not isinstance(box, list) or len(box) != 4 or any(type(n) is not int or n < 0 for n in box):
            raise PreviewError('crop must be [left, top, width, height] in pixels.')
        x, y, w, h = box
        if not w or not h or x + w > width or y + h > height:
            raise PreviewError(f'Crop outside {label}.')
        image = image.crop((x, y, x + w, y + h))
        label += f', crop {w}x{h} at {x},{y}'
    # Re-encode only pixels, never transmit source metadata or appended bytes.
    alpha = 'A' in image.getbands() or 'transparency' in image.info
    image = image.convert('RGBA' if alpha else 'RGB')
    image.info.clear()
    image.thumbnail((edge, edge), Image.Resampling.LANCZOS)
    # Keep lossless UI pixels first. Large photos may exceed the MCP budget;
    # trade resolution for size rather than truncating the data or the crop.
    buf = io.BytesIO()
    image.save(buf, 'PNG')
    mime = 'png'
    if buf.tell() > MAX_PREVIEW:
        mime = 'jpeg'
        if alpha:
            background = Image.new('RGB', image.size, 'white')
            background.paste(image, mask=image.getchannel('A'))
            image = background
        for limit in (edge, 1280, 896, 640):
            image.thumbnail((limit, limit), Image.Resampling.LANCZOS)
            buf = io.BytesIO()
            image.save(buf, 'JPEG', quality=90)
            if buf.tell() <= MAX_PREVIEW:
                break
        else:
            raise PreviewError('Preview exceeds 1 MiB. Use a smaller crop.')
    return [
        {'type': 'text', 'text': f'{label} → {image.width}x{image.height} {mime.upper()}'},
        {'type': 'image', 'mimeType': f'image/{mime}',
         'data': base64.b64encode(buf.getbuffer()).decode('ascii')},
    ]


def dispatch(request):
    if not isinstance(request, dict) or 'id' not in request:
        return None
    method = request.get('method')
    reply = {'jsonrpc': '2.0', 'id': request['id']}
    if method == 'initialize':
        reply['result'] = {'protocolVersion': '2025-11-25', 'capabilities': {'tools': {}},
                           'serverInfo': {'name': 'proteus-image-view', 'version': '1.0.0'}}
    elif method == 'ping':
        reply['result'] = {}
    elif method == 'tools/list':
        reply['result'] = {'tools': [TOOL]}
    elif method == 'tools/call':
        params = request.get('params')
        if not isinstance(params, dict) or params.get('name') != 'view':
            reply['error'] = {'code': -32602, 'message': 'Unknown tool'}
        else:
            try:
                reply['result'] = {'content': preview(params.get('arguments'))}
            except Exception as exc:
                # Never echo paths, decoder diagnostics or parts of the source.
                reason = str(exc) if isinstance(exc, PreviewError) else 'Cannot open this local image.'
                reply['result'] = {'isError': True, 'content': [{'type': 'text', 'text': reason}]}
    else:
        reply['error'] = {'code': -32601, 'message': 'Unknown method'}
    return reply


if __name__ == '__main__':
    for line in sys.stdin.buffer:
        try:
            response = dispatch(json.loads(line))
        except (ValueError, RecursionError):
            response = {'jsonrpc': '2.0', 'id': None, 'error': {'code': -32700, 'message': 'Parse error'}}
        if response is not None:
            print(json.dumps(response, separators=(',', ':')), flush=True)
