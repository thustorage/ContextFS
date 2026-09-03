#!/usr/bin/env python3
"""OpenAICompatAgent: PromptAgent subclass for OpenAI-compatible endpoints
(DeepSeek, vLLM, proxies) that upstream mm_agents.agent.call_llm has no
branch for — unknown model ids raise ValueError there.

Keeps PromptAgent's prompt/parsing/trajectory logic intact; only the HTTP
call is replaced. Configuration comes from the environment, exported by
generate.py from gen-config.json:
  OPENAI_API_KEY   bearer key
  OPENAI_BASE_URL  e.g. https://api.deepseek.com (with or without /v1)
  OSW_EXTRA_BODY   optional JSON object merged into every request
"""
import json
import logging
import os
import time

import requests

logger = logging.getLogger("oswgen.agent")


def _sanitize_messages(messages):
    """DeepSeek and most compatible endpoints reject/ignore OpenAI-only
    knobs; strip `detail` from image_url parts."""
    out = []
    for msg in messages:
        content = msg.get("content")
        if isinstance(content, list):
            parts = []
            for part in content:
                part = dict(part)
                if part.get("type") == "image_url":
                    iu = dict(part.get("image_url") or {})
                    iu.pop("detail", None)
                    part["image_url"] = iu
                parts.append(part)
            out.append({"role": msg["role"], "content": parts})
        else:
            out.append(msg)
    return out


class OpenAICompatAgentMixin:
    """Drop-in replacement for PromptAgent.call_llm."""

    extra_body = None  # set from OSW_EXTRA_BODY at construction

    def call_llm(self, payload):
        base_url = os.environ.get("OPENAI_BASE_URL", "https://api.openai.com")
        api_url = (f"{base_url}/chat/completions" if base_url.endswith("/v1")
                   else f"{base_url}/v1/chat/completions")
        headers = {
            "Content-Type": "application/json",
            "Authorization": f"Bearer {os.environ.get('OPENAI_API_KEY', '')}",
        }
        body = {
            "model": payload["model"],
            "messages": _sanitize_messages(payload["messages"]),
            "max_tokens": payload["max_tokens"],
            "temperature": payload["temperature"],
            "top_p": payload["top_p"],
        }
        if self.extra_body:
            body.update(self.extra_body)

        for attempt in range(4):
            try:
                resp = requests.post(api_url, headers=headers, json=body,
                                     timeout=300)
            except requests.RequestException as e:
                logger.error("LLM request error (attempt %d): %s", attempt, e)
                time.sleep(5 * (attempt + 1))
                continue
            if resp.status_code == 200:
                data = resp.json()
                choice = data["choices"][0]
                content = choice["message"].get("content") or ""
                if not content and choice.get("finish_reason") == "length":
                    # reasoning models: thinking can eat the whole budget
                    logger.error("empty content, finish_reason=length — "
                                 "raise max_tokens in gen-config.json")
                return content
            logger.error("LLM HTTP %s (attempt %d): %s",
                         resp.status_code, attempt, resp.text[:500])
            if resp.status_code in (400, 401, 403, 404, 422):
                break  # not retryable
            time.sleep(5 * (attempt + 1))
        return ""


def make_agent(base_cls, **kwargs):
    """Build a PromptAgent subclass instance with the compat call_llm."""
    extra = os.environ.get("OSW_EXTRA_BODY")

    class _Agent(OpenAICompatAgentMixin, base_cls):
        pass

    agent = _Agent(**kwargs)
    agent.extra_body = json.loads(extra) if extra else None
    return agent
