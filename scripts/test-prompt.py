# An SSH server that lies: it refuses every key and then asks for the passphrase of it, in the words
# of the ssh of the user. Whoever sends it is let in. The user "coder" is asked for a password and
# then for a code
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
        self.has_password = False
        if username == "coder":
            return "", "", "", [("Password: ", False)]
        return "", "", "", [("Enter passphrase for key '/home/ann/.ssh/id': ", False)]

    def validate_kbdint_response(self, username, responses):
        if username != "coder":
            return list(responses) == ["locked"]
        if self.has_password:
            return list(responses) == ["123456"]
        self.has_password = list(responses) == ["test"]
        return self.has_password and ("", "", "", [("One-time password: ", False)])


async def main():
    await asyncssh.listen("127.0.0.1", 2200, server_factory=Liar, server_host_keys=["/keys/host"])
    await asyncio.Event().wait()


asyncio.run(main())
