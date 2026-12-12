#!/bin/sh
set -e
cd "$(dirname "$0")/.."
exec checks/run cli pmu-snapshot query
