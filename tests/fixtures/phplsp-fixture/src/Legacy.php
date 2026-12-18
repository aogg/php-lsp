<?php

namespace App;

/**
 * 旧类（class_alias 别名边表测试：Old\Legacy -> App\Legacy）
 */
class Legacy
{
    public function legacyMethod(): string
    {
        return 'legacy';
    }
}
