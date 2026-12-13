The bottles of lapasUmuManager, one folder each: bottle.conf, *.shortcut, hooks.sh and the
Wine prefix in prefix/. Only the base user (the owner of /games/umuManager) changes them:

  lapasUmuManager bottles create <bottle>

Players run a bottle's shortcuts on a throw-away overlay of its prefix; what they keep between
runs (bottle.conf: persist, persist_registry) is stored in their own ~/.umuManager/<bottle>/.
