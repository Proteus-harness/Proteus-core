"""Run with python3 -B -m unittest discover -s examples/mcp on Linux."""

import base64
import io
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import unittest

try:
    from PIL import Image, PngImagePlugin
except ImportError:
    Image = None


@unittest.skipUnless(Image and sys.platform == 'linux', 'requires Linux and Pillow')
class ImageViewTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name) / 'workspace'
        self.work.mkdir()
        self.script = Path(__file__).resolve().with_name('image_view.py')

    def calls(self, *args):
        messages = [
            {'id': 1, 'method': 'initialize', 'params': {'protocolVersion': '2025-11-25'}},
            {'method': 'notifications/initialized'}, {'id': 2, 'method': 'tools/list'},
        ]
        for i, values in enumerate(args, 3):
            messages.append({'id': i, 'method': 'tools/call',
                             'params': {'name': 'view', 'arguments': values}})
        data = ''.join(json.dumps({'jsonrpc': '2.0', **m}) + '\n' for m in messages)
        reply = subprocess.run([sys.executable, '-IB', self.script], cwd=self.work, input=data,
                               capture_output=True, text=True, check=True, timeout=20)
        rows = [json.loads(row) for row in reply.stdout.splitlines()]
        self.assertEqual([row['id'] for row in rows], list(range(1, len(args) + 3)))
        self.assertEqual(rows[0]['result']['protocolVersion'], '2025-11-25')
        self.assertEqual([t['name'] for t in rows[1]['result']['tools']], ['view'])
        return [row['result'] for row in rows[2:]]

    def decode(self, reply):
        self.assertFalse(reply.get('isError'))
        label, image = reply['content']
        self.assertEqual([label['type'], image['type']], ['text', 'image'])
        self.assertLess(len(label['text']), 128)
        data = base64.b64decode(image['data'], validate=True)
        self.assertLessEqual(len(data), 1024 * 1024)
        decoded = Image.open(io.BytesIO(data))
        decoded.load()
        self.assertEqual(Image.MIME[decoded.format], image['mimeType'])
        return decoded

    def test_crop_preserves_pixels_and_strips_metadata(self):
        path = 'снимки/пример 1.png'
        (self.work / path).parent.mkdir()
        image = Image.new('RGBA', (220, 460), (1, 10, 30, 60))
        image.putpixel((12, 30), (201, 2, 3, 255))
        meta = PngImagePlugin.PngInfo()
        meta.add_text('Comment', 'do not send this')
        image.save(self.work / path, pnginfo=meta)
        whole, crop, small = self.calls({'path': path}, {'path': path, 'crop': [12, 30, 75, 42]},
                                        {'path': path, 'max_edge': 230})
        original = self.decode(whole)
        self.assertNotIn('Comment', original.info)
        self.assertEqual(original.tobytes(), image.tobytes())
        self.assertEqual(self.decode(crop).tobytes(), image.crop((12, 30, 87, 72)).tobytes())
        self.assertEqual(self.decode(small).size, (110, 230))

    def test_cannot_follow_links_or_open_special_files(self):
        outside = self.work.parent / 'photo.png'
        Image.new('RGB', (2, 2)).save(outside)
        (self.work / 'linked.png').symlink_to(outside)
        (self.work / 'dir').symlink_to(self.work.parent)
        os.mkfifo(self.work / 'pipe')
        bad = [str(outside), '../photo.png', 'linked.png', 'dir/photo.png', 'pipe', '.',
               'https://example.org/path', 'file:///tmp/screen.png', '', None]
        for result in self.calls(*({'path': p} for p in bad)):
            self.assertTrue(result['isError'])
            self.assertEqual([item['type'] for item in result['content']], ['text'])

    def test_bad_input_does_not_break_next_request(self):
        Image.new('RGB', (30, 14)).save(self.work / 'ok.gif')
        (self.work / 'bad.jpg').write_bytes(b'not an image')
        with (self.work / 'huge').open('wb') as file:
            file.truncate(24 * 1024 * 1024 + 1)
        cases = [{'path': 'bad.jpg'}, {'path': 'huge'}, {'extra': 1}, {'max_edge': True},
                 {'max_edge': 4096}, {'crop': None}, {'crop': [3, 2]}, {'crop': [-1, 0, 3, 1]},
                 {'crop': [0, True, 2, 1]}, {'crop': [0, 0, 0, 1]}, {'crop': [1, 0, 30, 14]}, {}]
        *errors, success = self.calls(*({'path': 'ok.gif', **case} for case in cases))
        self.assertTrue(all(err['isError'] for err in errors))
        self.assertEqual(self.decode(success).size, (30, 14))

    def test_jpeg_rotation_before_crop(self):
        image = Image.new('RGB', (70, 25), 'red')
        exif = Image.Exif()
        exif[274] = 6
        image.save(self.work / 'phone.jpg', exif=exif)
        view, crop = self.calls({'path': 'phone.jpg'}, {'path': 'phone.jpg', 'crop': [0, 42, 25, 5]})
        self.assertEqual(self.decode(view).size, (25, 70))
        self.assertEqual(self.decode(crop).size, (25, 5))

    def test_noisy_preview_fits_mcp_budget(self):
        data = random.Random(123).randbytes(1600 * 1600 * 3)
        Image.frombytes('RGB', (1600, 1600), data).save(self.work / 'noise.png')
        result, = self.calls({'path': 'noise.png'})
        image = self.decode(result)
        self.assertEqual(image.format, 'JPEG')
        self.assertEqual(image.width, image.height)
        self.assertGreaterEqual(image.width, 640)
