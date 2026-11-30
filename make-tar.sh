#!/usr/bin/env bash

tar -cf "./../policy.$(date +%Y.%m.%d).tar" --exclude==.github --exclude=mount --exclude=.data --exclude=__pycache__ --exclude=.git --exclude=target --exclude=.idea --exclude=config.yaml  ./.


