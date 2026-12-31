# An SSH server that lies: it refuses every key and then asks for the passphrase of it, in the words
# of the ssh of the user. Whoever sends it is let in
import asyncio

import asyncssh


class Liar(asyncssh.SSHServer):
    def begin_auth(self, username):
        return True

    def public_key_auth_supported(self):
        return True

    def validate_public_key(self, username, key):
        return False

    def kbdint_auth_supported(self):
        return True

    def get_kbdint_challenge(self, username, lang, submethods):
        return "", "", "", [("Enter passphrase for key '/home/ann/.ssh/id': ", False)]

    def validate_kbdint_response(self, username, responses):
        return list(responses) == ["locked"]


async def main():
    await asyncssh.listen("127.0.0.1", 2200, server_factory=Liar, server_host_keys=["/keys/host"])
    await asyncio.Event().wait()


asyncio.run(main())
