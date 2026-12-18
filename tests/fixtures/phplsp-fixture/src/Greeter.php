<?php

namespace App;

/**
 * 问候类（改名测试目标类 App\Greeter）
 */
class Greeter
{
    public function hello(string $name): string
    {
        return 'hello ' . $name;
    }
}
