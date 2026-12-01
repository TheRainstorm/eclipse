"""Keep product resolutions and only the independent plugin's additional closure."""
from pathlib import Path
import tempfile
import unittest

import consumer_lock

REG = 'registry+https://example.invalid/index'


class ConsumerLockTests(unittest.TestCase):
    def test_engine_owns_its_graph_and_plugin_only_edges_keep_their_versions(self):
        with tempfile.TemporaryDirectory() as temp:
            engine = Path(temp)/'engine'
            mirror = Path(temp)/'mirror'
            engine.mkdir()
            mirror.mkdir()
            def record(name, version, dependencies=(), registry=False):
                block = f'\n[[package]]\nname = "{name}"\nversion = "{version}"\n'
                if registry:
                    block += f'source = "{REG}"\nchecksum = "' + 'a'*64 + '"\n'
                if dependencies:
                    import json
                    block += 'dependencies = ' + json.dumps(list(dependencies)) + '\n'
                return block
            old = record('shared', '1.0.0', registry=True)
            new = record('shared', '2.0.0', registry=True)
            main = ('version = 4\n' + record('sdk', '0.25.1', ['shared','crypto']) + new +
                    record('crypto', '0.8.4', registry=True))
            frozen = ('version = 4\n' + record('plugin', '0.25.1', ['sdk','extra']) +
                      record('sdk', '0.25.1', ['shared','crypto']) + old +
                      record('crypto', '0.8.5', registry=True) + record('extra','0.6.0',['shared'],True))
            (engine/'Cargo.lock').write_text(main)
            (mirror/'Cargo.lock').write_text(frozen)
            consumer_lock.align(engine,mirror)
            result=consumer_lock.Lock(mirror/'Cargo.lock')
            self.assertEqual(set(result.names), {'sdk','plugin','shared','crypto','extra'})
            self.assertEqual(result.names['crypto'], [('crypto','0.8.4',REG)])
            self.assertEqual({k[1] for k in result.names['shared']}, {'1.0.0','2.0.0'})
            self.assertIn('shared 2.0.0',result.packages[('sdk','0.25.1','')]['dependencies'])
            self.assertIn('shared 1.0.0',result.packages[('extra','0.6.0',REG)]['dependencies'])
            self.assertEqual((engine/'Cargo.lock').read_text(), main)


if __name__ == '__main__':
    unittest.main()
