#!/usr/bin/env bash

cd /home/user/jellyfin-policy-cache

tar -cf "./../policy.$(date +%Y.%m.%d).tar" --exclude=make-tar --exclude=mount-secondary --exclude=mount --exclude=.data --exclude=__pycache__ --exclude=.git --exclude=target --exclude=.idea --exclude=config.yaml  ./.


