#!/bin/bash
cd "$(dirname "$0")"
xattr -cr "星TAP视频连环画.app" 2>/dev/null || true
open "星TAP视频连环画.app"
